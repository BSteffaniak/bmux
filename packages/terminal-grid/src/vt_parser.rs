//! Private, bounded terminal syntax decoder.
//!
//! The control-state organization follows Paul Williams' DEC ANSI parser
//! (<https://vt100.net/emu/dec_ansi_parser>). UTF-8 text and raw C1 handling follow
//! the existing byte-stream contract rather than enabling eight-bit introducers.
//! Storage is fixed-size. Legacy string families retain their truncation
//! behavior; OSC 22 overflow is rejected wholesale, including after hydration.

/// The selector a replay prefix gives an OSC whose own selector rules out OSC 22: any byte
/// that neither begins "22" nor ends a selector does, and the OSC stays one no performer acts on.
const NON_POINTER_OSC_SELECTOR: u8 = b'-';

#[derive(Debug)]
pub(crate) struct Params {
    values: [u16; 32],
    ends: [usize; 32],
    used: usize,
    groups: usize,
}

impl Params {
    const fn new() -> Self {
        Self {
            values: [0; 32],
            ends: [0; 32],
            used: 0,
            groups: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.groups
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.groups == 0
    }
    pub(crate) fn iter(&self) -> ParamsIter<'_> {
        ParamsIter {
            params: self,
            group: 0,
            start: 0,
        }
    }

    fn clear(&mut self) {
        // A group's end reads as 0 until written: the first one's here, each next one's as the
        // group before it closes.
        self.ends[0] = 0;
        self.used = 0;
        self.groups = 0;
    }

    /// Group `index`, if there is one.
    pub(crate) fn group(&self, index: usize) -> Option<&[u16]> {
        if index >= self.len() {
            return None;
        }
        let start = index
            .checked_sub(1)
            .map_or(0, |previous| self.ends[previous]);
        Some(&self.values[start..self.ends[index]])
    }

    // A colon extends the current group; a semicolon or final closes it.
    fn append(&mut self, value: u16, close: bool) -> bool {
        if self.used == self.values.len() {
            return false;
        }
        self.values[self.used] = value;
        self.used += 1;
        self.ends[self.groups] = self.used;
        if close {
            self.groups += 1;
            if let Some(next) = self.ends.get_mut(self.groups) {
                *next = 0;
            }
        }
        true
    }

    fn finish(&mut self, value: u16) -> bool {
        if self.append(value, true) {
            return true;
        }
        // If overflow occurred within a colon group, expose its stored prefix.
        if self.groups < self.ends.len() && self.ends[self.groups] == self.used {
            self.groups += 1;
        }
        false
    }
}

pub(crate) struct ParamsIter<'a> {
    params: &'a Params,
    group: usize,
    start: usize,
}

impl<'a> Iterator for ParamsIter<'a> {
    type Item = &'a [u16];
    fn next(&mut self) -> Option<Self::Item> {
        if self.params.is_empty() || self.group == self.params.len() {
            return None;
        }
        let end = self.params.ends[self.group];
        let result = &self.params.values[self.start..end];
        self.start = end;
        self.group += 1;
        Some(result)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.params.len() - self.group;
        (remaining, Some(remaining))
    }
}
impl ExactSizeIterator for ParamsIter<'_> {}
impl<'a> IntoIterator for &'a Params {
    type Item = &'a [u16];
    type IntoIter = ParamsIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Where something in a chunk of input begins: at an offset in the chunk, or in an earlier chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkMark {
    /// In an earlier chunk (bytes a performer still holds, if any).
    Before,
    /// At this offset in the chunk.
    At(usize),
}

/// A string a performer streams instead of the parser handling it: its payload goes to the
/// performer as it arrives, unbounded, and the parser applies none of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamedString {
    /// An APC string beginning `G` (Kitty graphics), ended by ST or BEL.
    Apc,
    /// A DCS string the performer accepted ([`Perform::stream_dcs`]), ended by ST (BEL is data).
    Dcs,
    /// An OSC string beginning with [`Perform::STREAMED_OSC_PREFIX`], ended by ST or BEL.
    Osc,
}

pub(crate) trait Perform {
    /// Whether text and the controls within it ([`Self::print`], [`Self::execute`] in the text
    /// state) mean anything to this performer. One that ignores them lets the parser skip from
    /// one escape to the next, since nothing else in text changes the parser's state.
    const OBSERVES_TEXT: bool = true;
    /// Whether CSI sequences other than private ones (`CSI ?`, and `CSI >`, `CSI <` and `CSI =`
    /// for the kitty keyboard protocol) and soft resets (`CSI ! p`) mean anything to this
    /// performer.
    /// One that ignores them lets the parser discard such a sequence from its first byte instead
    /// of parsing its parameters.
    const OBSERVES_PLAIN_CSI: bool = true;

    /// Whether APC strings beginning `G` are streamed ([`StreamedString::Apc`]); otherwise APC
    /// strings are discarded.
    const STREAMS_APC: bool = false;
    /// Whether DCS strings may be streamed: [`Self::stream_dcs`] is asked for each.
    const STREAMS_DCS: bool = false;
    /// OSC strings beginning with this prefix (empty: none) are streamed from the byte after it.
    const STREAMED_OSC_PREFIX: &'static [u8] = b"";

    /// Whether to stream the DCS string this header begins instead of [`Self::hook`]ing it.
    fn stream_dcs(
        &mut self,
        _params: &Params,
        _intermediates: &[u8],
        _ignore: bool,
        _action: char,
    ) -> bool {
        false
    }
    /// A streamed string begins; its payload follows in [`Self::string_data`].
    fn string_start(&mut self, _kind: StreamedString) {}
    /// Payload of the streamed string, in order, as it arrives.
    fn string_data(&mut self, _data: &[u8]) {}
    /// The streamed string ended: `completed` by its terminator, or cancelled (CAN, SUB, or an
    /// ESC beginning something else).
    fn string_end(&mut self, _completed: bool) {}
    /// The input from `from` to `to` (an offset in this chunk) was not output the parser applied:
    /// a streamed string with its introducer and terminator, or the start of a sequence that might
    /// have begun one, cancelled by CAN or SUB. Only performers that stream are told.
    fn cut(&mut self, _from: ChunkMark, _to: usize) {}
    /// The chunk ends inside a sequence, begun at `from`, that might yet begin a streamed string:
    /// whether its bytes are output is decided by what follows. Only performers that stream are
    /// told.
    fn hold(&mut self, _from: ChunkMark) {}

    fn print(&mut self, _character: char) {}
    /// Print a run of printable ASCII (`0x20..=0x7e`), each byte as [`Self::print`] would: a
    /// performer can write the run at once instead of character by character.
    fn print_ascii(&mut self, text: &[u8]) {
        for &byte in text {
            self.print(char::from(byte));
        }
    }
    /// Print a run of text without control characters (C0, DEL and C1), each character as
    /// [`Self::print`] would.
    fn print_text(&mut self, text: &str) {
        for character in text.chars() {
            self.print(character);
        }
    }
    fn execute(&mut self, _byte: u8) {}
    fn hook(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, _action: char) {}
    fn put(&mut self, _byte: u8) {}
    fn unhook(&mut self) {}
    /// An OSC string begins.
    fn osc_start(&mut self) {}
    /// One byte of the OSC string's payload, `;` separators included, as it arrives (not
    /// bounded by the parser's own buffer).
    fn osc_put(&mut self, _byte: u8) {}
    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {}
    fn csi_dispatch(
        &mut self,
        _params: &Params,
        _intermediates: &[u8],
        _ignore: bool,
        _action: char,
    ) {
    }
    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, _byte: u8) {}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Text,
    Escape,
    EscapeCollect,
    CsiStart,
    CsiNumbers,
    CsiCollect,
    CsiDiscard,
    DcsStart,
    DcsNumbers,
    DcsCollect,
    DcsDiscard,
    DcsData,
    Osc,
    OscEscape,
    StringDiscard,
    /// After `ESC _`, for a performer that streams APC strings: the next byte decides.
    ApcStart,
    /// Inside a streamed string.
    Stream(StreamedString),
    /// An ESC inside a streamed string: ST if `\` follows, else the string is cancelled.
    StreamEscape(StreamedString),
}

/// The length of the run of printable ASCII (`0x20..=0x7e`) `bytes` begin with, found eight bytes
/// at a time.
#[inline]
fn printable_ascii(bytes: &[u8]) -> usize {
    const ONES: u64 = 0x0101_0101_0101_0101;
    let (words, rest) = bytes.as_chunks::<8>();
    for (index, word) in words.iter().enumerate() {
        let word = u64::from_le_bytes(*word);
        // The top bit of each byte below 0x20, equal to 0x7f, or above it. A borrow or carry may
        // set it wrongly, but only above a byte that is rightly marked, and the lowest is taken.
        let marked =
            (word.wrapping_sub(ONES * 0x20) | word.wrapping_add(ONES) | word) & (ONES * 0x80);
        if marked != 0 {
            return index * 8 + marked.trailing_zeros() as usize / 8;
        }
    }
    let tail = rest
        .iter()
        .position(|byte| !(0x20..=0x7e).contains(byte))
        .unwrap_or(rest.len());
    words.len() * 8 + tail
}

/// The part of a chunk checked to be valid UTF-8 so far, so that each byte is checked once however
/// many runs of text it holds.
#[derive(Default)]
struct Decoded<'a> {
    start: usize,
    text: &'a str,
}

impl<'a> Decoded<'a> {
    /// Print the run of text that begins with the character of more than one byte at `index`.
    /// Returns the bytes taken: none if there is no whole valid one. Out of line, to keep the loop
    /// over escapes and ASCII small.
    #[inline(never)]
    fn print_run<P: Perform>(&mut self, performer: &mut P, bytes: &'a [u8], index: usize) -> usize {
        let text = self.printable_run(bytes, index);
        if !text.is_empty() {
            performer.print_text(text);
        }
        text.len()
    }

    /// The text from `index` of `bytes` up to the next control character (C0, DEL or C1), invalid
    /// UTF-8 or character cut off by the chunk's end. `index` must not be inside a character.
    fn printable_run(&mut self, bytes: &'a [u8], index: usize) -> &'a str {
        let known = |decoded: &Self| {
            let text = decoded.text.get(index.checked_sub(decoded.start)?..)?;
            (!text.is_empty()).then_some(text)
        };
        let text = known(self).unwrap_or_else(|| {
            let rest = &bytes[index..];
            self.start = index;
            self.text = std::str::from_utf8(rest).unwrap_or_else(|error| {
                std::str::from_utf8(&rest[..error.valid_up_to()]).unwrap_or_default()
            });
            self.text
        });
        let mut end = 0;
        let encoded = text.as_bytes();
        while let Some(&byte) = encoded.get(end) {
            // U+0080 to U+009F are encoded as C2 and themselves.
            if byte < 0x20 || byte == 0x7f || (byte == 0xc2 && encoded[end + 1] < 0xa0) {
                break;
            }
            end += 1;
        }
        &text[..end]
    }
}

pub(crate) struct Parser<const OSC_RAW_BUF_SIZE: usize = 1024> {
    state: State,
    params: Params,
    number: u16,
    intermediates: [u8; 2],
    intermediate_len: usize,
    ignored: bool,
    osc: [u8; OSC_RAW_BUF_SIZE],
    osc_len: usize,
    osc_ends: [usize; 16],
    osc_args: usize,
    osc_overflow: bool,
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_expected: usize,
    /// The offset in the current chunk of the byte being consumed.
    at: usize,
    /// Where the escape sequence in progress began (its ESC).
    sequence_start: ChunkMark,
    /// Where the streamed string in progress began (its introducer's ESC).
    stream_start: ChunkMark,
    /// The ESC inside a streamed string ([`State::StreamEscape`]).
    stream_escape: ChunkMark,
    /// Bytes of the performer's streamed OSC prefix the OSC string in progress matches so far
    /// (`usize::MAX`: it does not).
    osc_match: usize,
    /// Consume every byte through the general state machine, with no runs taken at once: the
    /// reference the fast paths are tested against.
    #[cfg(test)]
    pub(crate) per_byte: bool,
}

impl Parser {
    pub(crate) fn new() -> Self {
        Self::new_with_size()
    }

    /// Whether the bytes so far end between sequences, with no partial character.
    pub(crate) fn between_sequences(&self) -> bool {
        self.state == State::Text && self.utf8_len == 0
    }
}

impl<const N: usize> Parser<N> {
    pub(crate) fn new_with_size() -> Self {
        Self {
            state: State::Text,
            params: Params::new(),
            number: 0,
            intermediates: [0; 2],
            intermediate_len: 0,
            ignored: false,
            osc: [0; N],
            osc_len: 0,
            osc_ends: [0; 16],
            osc_args: 0,
            osc_overflow: false,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
            at: 0,
            sequence_start: ChunkMark::Before,
            stream_start: ChunkMark::Before,
            stream_escape: ChunkMark::Before,
            osc_match: usize::MAX,
            #[cfg(test)]
            per_byte: false,
        }
    }

    /// In a CSI or DCS header's parameters, a run of digits and separators only accumulates
    /// numbers: take the run at once. Returns the bytes taken.
    fn parameter_run(&mut self, bytes: &[u8]) -> usize {
        let numbers = match self.state {
            State::CsiStart | State::CsiNumbers => State::CsiNumbers,
            State::DcsStart | State::DcsNumbers => State::DcsNumbers,
            _ => return 0,
        };
        // One pass, as `parameter` would take each byte, with the number in a register.
        let mut number = self.number;
        let mut run = 0;
        for &byte in bytes {
            match byte {
                b'0'..=b'9' | b':' | b';' if self.params.used == 32 => self.ignored = true,
                b'0'..=b'9' => {
                    number = number
                        .saturating_mul(10)
                        .saturating_add(u16::from(byte - b'0'));
                }
                b':' | b';' => {
                    self.params.append(number, byte == b';');
                    number = 0;
                }
                _ => break,
            }
            run += 1;
        }
        self.number = number;
        if run > 0 {
            self.state = numbers;
        }
        run
    }

    /// Whether the performer streams any string: only then are spans cut and held.
    const fn streams<P: Perform>() -> bool {
        P::STREAMS_APC || P::STREAMS_DCS || !P::STREAMED_OSC_PREFIX.is_empty()
    }

    pub(crate) fn advance<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) {
        // Whatever is in progress began before this chunk.
        self.sequence_start = ChunkMark::Before;
        self.stream_start = ChunkMark::Before;
        self.stream_escape = ChunkMark::Before;
        self.advance_bytes(performer, bytes);
        if Self::streams::<P>() {
            self.finish_chunk(performer, bytes.len());
        }
    }

    fn advance_bytes<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) {
        let mut offset = 0;
        if self.utf8_len != 0 {
            let count = (4 - self.utf8_len).min(bytes.len());
            self.utf8[self.utf8_len..self.utf8_len + count].copy_from_slice(&bytes[..count]);
            self.utf8_len += count;
            offset = self.complete_saved_utf8(performer, count);
        }
        #[cfg(test)]
        if self.per_byte {
            for (index, &byte) in bytes.iter().enumerate().skip(offset) {
                self.at = index;
                self.consume(performer, byte);
            }
            return;
        }
        if P::OBSERVES_TEXT {
            let mut index = offset;
            let mut decoded = Decoded::default();
            while index < bytes.len() {
                let run = match self.state {
                    // Printable ASCII in text is printed byte by byte with no state change: hand
                    // the performer the whole run.
                    State::Text if self.utf8_len == 0 => {
                        let run = printable_ascii(&bytes[index..]);
                        if run > 0 {
                            performer.print_ascii(&bytes[index..index + run]);
                            run
                        } else if bytes[index] >= 0xc2 {
                            decoded.print_run(performer, bytes, index)
                        } else {
                            0
                        }
                    }
                    State::CsiStart | State::CsiNumbers | State::DcsStart | State::DcsNumbers => {
                        self.parameter_run(&bytes[index..])
                    }
                    // A streamed string's payload runs to the next byte that could end it.
                    State::Stream(kind) => {
                        let rest = &bytes[index..];
                        let mut run = memchr::memchr3(0x1b, 0x18, 0x1a, rest).unwrap_or(rest.len());
                        if kind != StreamedString::Dcs
                            && let Some(bell) = memchr::memchr(0x07, &rest[..run])
                        {
                            run = bell;
                        }
                        if run > 0 {
                            performer.string_data(&rest[..run]);
                        }
                        run
                    }
                    _ => 0,
                };
                if run > 0 {
                    index += run;
                    continue;
                }
                self.at = index;
                self.consume(performer, bytes[index]);
                index += 1;
            }
            return;
        }
        let mut index = offset;
        while index < bytes.len() {
            if self.state == State::Text {
                // Only an escape leaves text; what lies before it would be printed or executed,
                // which this performer ignores, so a partial UTF-8 character is dropped with it.
                self.utf8_len = 0;
                match bytes[index..].iter().position(|&byte| byte == 0x1b) {
                    Some(skipped) => index += skipped,
                    None => return,
                }
            }
            self.at = index;
            self.consume(performer, bytes[index]);
            index += 1;
        }
    }

    /// At the end of a chunk: what a streamed string in progress took of it is cut, and a sequence
    /// that might yet begin one is held.
    fn finish_chunk<P: Perform>(&mut self, performer: &mut P, len: usize) {
        match self.state {
            State::Stream(_) => performer.cut(self.stream_start, len),
            State::StreamEscape(_) => {
                // The ESC decides with the next byte: ST, or the start of something else.
                if let ChunkMark::At(escape) = self.stream_escape {
                    performer.cut(self.stream_start, escape);
                }
                performer.hold(self.stream_escape);
            }
            _ if self.undecided::<P>() => performer.hold(self.sequence_start),
            _ => {}
        }
    }

    /// Whether the sequence in progress might yet begin a string the performer streams.
    fn undecided<P: Perform>(&self) -> bool {
        match self.state {
            State::Escape | State::ApcStart => true,
            State::DcsStart | State::DcsNumbers => P::STREAMS_DCS && self.intermediate_len == 0,
            State::Osc => self.osc_match < P::STREAMED_OSC_PREFIX.len(),
            _ => false,
        }
    }

    /// One byte of a streamed string, or of the APC introducer before it. Returns whether it was
    /// consumed; otherwise (an ESC that began something else) it is consumed as in an escape.
    fn stream_byte<P: Perform>(&mut self, performer: &mut P, byte: u8) -> bool {
        match self.state {
            State::ApcStart => match byte {
                b'G' | 0x1b => {
                    self.stream_start = self.sequence_start;
                    performer.string_start(StreamedString::Apc);
                    if byte == b'G' {
                        self.state = State::Stream(StreamedString::Apc);
                        performer.string_data(b"G");
                    } else {
                        self.stream_escape = ChunkMark::At(self.at);
                        self.state = State::StreamEscape(StreamedString::Apc);
                    }
                    true
                }
                // An empty string, ended.
                0x07 => {
                    performer.cut(self.sequence_start, self.at + 1);
                    self.state = State::Text;
                    true
                }
                0x18 | 0x1a => false,
                // Not Kitty graphics: discarded as any other APC string.
                _ => {
                    self.state = State::StringDiscard;
                    true
                }
            },
            State::Stream(kind) => {
                match byte {
                    0x1b => {
                        self.stream_escape = ChunkMark::At(self.at);
                        self.state = State::StreamEscape(kind);
                    }
                    0x07 if kind != StreamedString::Dcs => {
                        self.end_stream(performer, true, self.at + 1);
                    }
                    0x18 | 0x1a => {
                        performer.string_end(false);
                        performer.cut(self.stream_start, self.at);
                        performer.execute(byte);
                        self.state = State::Text;
                    }
                    _ => performer.string_data(&[byte]),
                }
                true
            }
            State::StreamEscape(_) => {
                if byte == b'\\' {
                    self.end_stream(performer, true, self.at + 1);
                    return true;
                }
                // The ESC begins something else: the string is cancelled before it.
                performer.string_end(false);
                if let ChunkMark::At(escape) = self.stream_escape {
                    performer.cut(self.stream_start, escape);
                }
                self.sequence_start = self.stream_escape;
                self.clear_header();
                self.state = State::Escape;
                false
            }
            _ => false,
        }
    }

    /// While an OSC string matches the performer's streamed prefix, `byte` extends the match (and
    /// completing it starts streaming the string); a mismatch leaves an ordinary string. Returns
    /// whether the string is now streamed.
    fn streamed_osc_prefix<P: Perform>(&mut self, performer: &mut P, byte: u8) -> bool {
        let prefix = P::STREAMED_OSC_PREFIX;
        if self.osc_match >= prefix.len() {
            return false;
        }
        if prefix[self.osc_match] != byte {
            self.osc_match = usize::MAX;
            return false;
        }
        self.osc_match += 1;
        if self.osc_match < prefix.len() {
            return false;
        }
        self.stream_start = self.sequence_start;
        self.state = State::Stream(StreamedString::Osc);
        performer.string_start(StreamedString::Osc);
        true
    }

    fn end_stream<P: Perform>(&mut self, performer: &mut P, completed: bool, to: usize) {
        performer.string_end(completed);
        performer.cut(self.stream_start, to);
        self.state = State::Text;
    }

    /// A bounded, normalized syntax prefix for semantic restoration.
    ///
    /// Feed this to a fresh decoder with a no-op performer. Completed callbacks
    /// must not be replayed into an application. OSC 22 payloads are retained
    /// so a split request has identical semantics after hydration; other string
    /// payloads remain omitted, though an OSC that can no longer become OSC 22
    /// says so. Numeric groups and ignore flags are retained.
    /// Storage remains bounded by the OSC capacity plus fixed header overhead.
    ///
    /// Replaces caller-owned storage, retaining its capacity for reuse. Normal
    /// text without partial UTF-8 writes nothing and never reserves storage.
    pub(crate) fn write_replay_prefix(&self, prefix: &mut Vec<u8>) {
        prefix.clear();
        match self.state {
            State::Text => prefix.extend_from_slice(&self.utf8[..self.utf8_len]),
            State::Osc | State::OscEscape => self.write_osc_prefix(prefix),
            State::StringDiscard | State::ApcStart | State::Stream(StreamedString::Apc) => {
                prefix.extend_from_slice(b"\x1b_");
            }
            State::Stream(StreamedString::Osc) => prefix.extend_from_slice(b"\x1b]"),
            State::StreamEscape(kind) => {
                prefix.extend_from_slice(match kind {
                    StreamedString::Apc => b"\x1b_\x1b",
                    StreamedString::Dcs => b"\x1bPq\x1b",
                    StreamedString::Osc => b"\x1b]\x1b",
                });
            }
            State::DcsData | State::Stream(StreamedString::Dcs) => {
                prefix.extend_from_slice(b"\x1bPq");
            }
            State::DcsDiscard => prefix.extend_from_slice(b"\x1bP $0"),
            State::CsiDiscard => prefix.extend_from_slice(b"\x1b[ $0"),
            State::Escape | State::EscapeCollect => {
                prefix.push(0x1b);
                prefix.extend_from_slice(&self.intermediates[..self.intermediate_len]);
                if self.ignored {
                    prefix.push(b' ');
                }
            }
            State::CsiStart
            | State::CsiNumbers
            | State::CsiCollect
            | State::DcsStart
            | State::DcsNumbers
            | State::DcsCollect => {
                let dcs = matches!(
                    self.state,
                    State::DcsStart | State::DcsNumbers | State::DcsCollect
                );
                prefix.extend_from_slice(if dcs { b"\x1bP" } else { b"\x1b[" });
                let intermediates = &self.intermediates[..self.intermediate_len];
                // A private marker precedes numeric parameters, while ordinary
                // intermediates follow them. Their stored order is significant.
                let private = usize::from(intermediates.first().is_some_and(|byte| *byte >= 0x3c));
                prefix.extend_from_slice(&intermediates[..private]);
                let mut group = 0;
                for index in 0..self.params.used {
                    Self::write_number(prefix, self.params.values[index]);
                    let closed = group < self.params.groups && self.params.ends[group] == index + 1;
                    prefix.push(if closed { b';' } else { b':' });
                    if closed {
                        group += 1;
                    }
                }
                if self.params.used != 0
                    || self.number != 0
                    || matches!(self.state, State::CsiNumbers | State::DcsNumbers)
                {
                    Self::write_number(prefix, self.number);
                }
                if self.ignored && self.params.used == 32 {
                    prefix.push(b'0');
                }
                prefix.extend_from_slice(&intermediates[private..]);
                if self.ignored && self.params.used < 32 {
                    // Overflow of the two-byte intermediate storage. The first
                    // two bytes remain unchanged and excess bytes are ignored.
                    prefix.push(b' ');
                }
            }
        }
    }

    fn write_osc_prefix(&self, prefix: &mut Vec<u8>) {
        prefix.extend_from_slice(b"\x1b]");
        // Retain even the first '2': a snapshot can split the selector.
        let pointer_prefix = self.osc_args == 0
            && (self.osc_len == 0 || b"22".starts_with(&self.osc[..self.osc_len]));
        // A hyperlink is retained too: losing its close would leave a link open.
        let hyperlink =
            self.is_hyperlink_osc() || (self.osc_args == 0 && self.osc[..self.osc_len] == *b"8");
        if !self.is_pointer_osc() && !pointer_prefix && !hyperlink {
            // Its selector already rules out OSC 22: a bare introducer would let the bytes
            // after the prefix choose another selector than they do here.
            prefix.push(NON_POINTER_OSC_SELECTOR);
        } else if self.osc_overflow {
            // Recreate discard state, never a valid retained prefix.
            prefix.extend_from_slice(if hyperlink { b"8;" } else { b"22;" });
            prefix.resize(prefix.len() + N + 1, b'x');
        } else {
            let mut start = 0;
            for end in &self.osc_ends[..self.osc_args] {
                prefix.extend_from_slice(&self.osc[start..*end]);
                prefix.push(b';');
                start = *end;
            }
            prefix.extend_from_slice(&self.osc[start..self.osc_len]);
        }
        if self.state == State::OscEscape {
            prefix.push(0x1b);
        }
    }

    fn write_number(prefix: &mut Vec<u8>, value: u16) {
        let mut digits = [0; 5];
        let mut index = digits.len();
        let mut remaining = value;
        loop {
            index -= 1;
            // The remainder is bounded by nine.
            digits[index] = b'0' + u8::try_from(remaining % 10).unwrap_or(0);
            remaining /= 10;
            if remaining == 0 {
                break;
            }
        }
        prefix.extend_from_slice(&digits[index..]);
    }

    // Completing saved text deliberately uses a bounded lookahead. The pinned
    // byte-stream contract prints one saved scalar, reprocesses malformed bytes,
    // and consumes a valid prefix before an error even if it contains more than
    // one scalar. Do not normalize this into chunk-independent UTF-8 decoding.
    fn complete_saved_utf8<P: Perform>(&mut self, performer: &mut P, added: usize) -> usize {
        let original = self.utf8_len - added;
        match std::str::from_utf8(&self.utf8[..self.utf8_len]) {
            Ok(text) => {
                let length = text.chars().next().map_or(0, |character| {
                    performer.print(character);
                    character.len_utf8()
                });
                self.utf8_len = 0;
                length.saturating_sub(original)
            }
            Err(error) if error.valid_up_to() != 0 => {
                let end = error.valid_up_to();
                if let Ok(text) = std::str::from_utf8(&self.utf8[..end])
                    && let Some(character) = text.chars().next()
                {
                    performer.print(character);
                }
                self.utf8_len = 0;
                end.saturating_sub(original)
            }
            Err(error) => {
                if let Some(length) = error.error_len() {
                    performer.print('\u{fffd}');
                    self.utf8_len = 0;
                    length.saturating_sub(original)
                } else {
                    added
                }
            }
        }
    }

    fn clear_header(&mut self) {
        self.params.clear();
        self.number = 0;
        self.intermediate_len = 0;
        self.ignored = false;
    }

    fn collect(&mut self, byte: u8) {
        if self.intermediate_len < self.intermediates.len() {
            self.intermediates[self.intermediate_len] = byte;
            self.intermediate_len += 1;
        } else {
            self.ignored = true;
        }
    }

    fn parameter(&mut self, byte: u8) {
        if self.params.used == 32 {
            self.ignored = true;
            return;
        }
        match byte {
            b'0'..=b'9' => {
                self.number = self
                    .number
                    .saturating_mul(10)
                    .saturating_add(u16::from(byte - b'0'));
            }
            b':' | b';' => {
                self.params.append(self.number, byte == b';');
                self.number = 0;
            }
            _ => {}
        }
    }

    fn finish_header(&mut self) {
        if !self.params.finish(self.number) {
            self.ignored = true;
        }
    }

    fn is_pointer_osc(&self) -> bool {
        self.osc_args != 0 && self.osc_ends[0] == 2 && self.osc[..2] == *b"22"
    }

    /// An OSC 8 hyperlink: one the buffer cut short (or holding a control) must close the open
    /// link, never open a truncated one or leave the previous one open.
    fn is_hyperlink_osc(&self) -> bool {
        self.osc_args != 0 && self.osc_ends[0] == 1 && self.osc[0] == b'8'
    }

    fn end_string<P: Perform>(&mut self, performer: &mut P, bell: bool) {
        match self.state {
            State::DcsData => performer.unhook(),
            State::Osc | State::OscEscape => {
                if self.is_pointer_osc() && self.osc_overflow {
                    return;
                }
                if self.is_hyperlink_osc() && self.osc_overflow {
                    performer.osc_dispatch(&[b"8", b"", b""], bell);
                    return;
                }
                if self.osc_args < 16 {
                    self.osc_ends[self.osc_args] = self.osc_len;
                    self.osc_args += 1;
                }
                let mut args: [&[u8]; 16] = [&[]; 16];
                let mut start = 0;
                for (index, arg) in args.iter_mut().enumerate().take(self.osc_args) {
                    let end = self.osc_ends[index];
                    *arg = &self.osc[start..end];
                    start = end;
                }
                performer.osc_dispatch(&args[..self.osc_args], bell);
            }
            _ => {}
        }
    }

    // OSC 22 needs a complete ST before exposing a request. Keep legacy OSC
    // callback timing unchanged for all other families.
    fn pointer_string_control<P: Perform>(&mut self, performer: &mut P, byte: u8) -> bool {
        if self.state == State::OscEscape {
            if byte == b'\\' {
                self.end_string(performer, false);
                self.state = State::Text;
                return true;
            }
            self.state = State::Escape;
            self.clear_header();
        } else if self.state == State::Osc && self.is_pointer_osc() {
            if byte == 0x1b {
                self.sequence_start = ChunkMark::At(self.at);
                self.state = State::OscEscape;
                return true;
            }
            if matches!(byte, 0x18 | 0x1a) {
                self.state = State::Text;
                return true;
            }
        }
        false
    }

    fn consume<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        if self.state == State::Text && self.utf8_len != 0 && self.continue_utf8(performer, byte) {
            return;
        }
        if Self::streams::<P>()
            && matches!(
                self.state,
                State::ApcStart | State::Stream(_) | State::StreamEscape(_)
            )
            && self.stream_byte(performer, byte)
        {
            return;
        }
        if self.pointer_string_control(performer, byte) {
            return;
        }
        // These interruptions run exit callbacks before the incoming action.
        match byte {
            0x18 | 0x1a => {
                // A start that might have begun a streamed string is cancelled with it.
                if Self::streams::<P>() && self.undecided::<P>() {
                    performer.cut(self.sequence_start, self.at);
                }
                self.end_string(performer, false);
                performer.execute(byte);
                self.state = State::Text;
                return;
            }
            0x1b => {
                self.end_string(performer, false);
                self.clear_header();
                self.sequence_start = ChunkMark::At(self.at);
                self.state = State::Escape;
                return;
            }
            _ => {}
        }
        if self.state == State::Osc && self.streamed_osc_prefix(performer, byte) {
            return;
        }
        match self.state {
            State::Text => self.text(performer, byte),
            State::Escape | State::EscapeCollect => self.escape(performer, byte),
            State::CsiStart
            | State::CsiNumbers
            | State::CsiCollect
            | State::DcsStart
            | State::DcsNumbers
            | State::DcsCollect => self.header(performer, byte),
            State::CsiDiscard => match byte {
                0x00..=0x1f => performer.execute(byte),
                0x40..=0x7e => self.state = State::Text,
                _ => {}
            },
            State::DcsData => match byte {
                0x9c => {
                    performer.unhook();
                    self.state = State::Text;
                }
                0x00..=0x7e => performer.put(byte),
                _ => {}
            },
            State::Osc => match byte {
                0x07 => {
                    self.end_string(performer, true);
                    self.state = State::Text;
                }
                0x00..=0x1f => {
                    if self.is_pointer_osc() || self.is_hyperlink_osc() {
                        self.osc_overflow = true;
                    }
                }
                b';' => {
                    performer.osc_put(byte);
                    if self.osc_args < 16 {
                        self.osc_ends[self.osc_args] = self.osc_len;
                        self.osc_args += 1;
                    } else {
                        self.osc_overflow = true;
                    }
                }
                _ => {
                    performer.osc_put(byte);
                    if self.osc_len < N && self.osc_args < 16 {
                        self.osc[self.osc_len] = byte;
                        self.osc_len += 1;
                    } else {
                        self.osc_overflow = true;
                    }
                }
            },
            State::OscEscape => unreachable!("handled before control dispatch"),
            State::DcsDiscard => {
                if byte == 0x9c {
                    self.state = State::Text;
                }
            }
            // Consumed by `stream_byte`.
            State::StringDiscard | State::ApcStart | State::Stream(_) | State::StreamEscape(_) => {}
        }
    }

    fn escape<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x1f => performer.execute(byte),
            0x20..=0x2f => {
                self.collect(byte);
                self.state = State::EscapeCollect;
            }
            b'[' if self.state == State::Escape => {
                self.clear_header();
                self.state = State::CsiStart;
            }
            b'P' if self.state == State::Escape => {
                self.clear_header();
                self.state = State::DcsStart;
            }
            b']' if self.state == State::Escape => {
                self.osc_len = 0;
                self.osc_args = 0;
                self.osc_overflow = false;
                self.osc_match = if P::STREAMED_OSC_PREFIX.is_empty() {
                    usize::MAX
                } else {
                    0
                };
                self.state = State::Osc;
                performer.osc_start();
            }
            b'_' if self.state == State::Escape && P::STREAMS_APC => self.state = State::ApcStart,
            b'X' | b'^' | b'_' if self.state == State::Escape => self.state = State::StringDiscard,
            0x30..=0x7e => {
                performer.esc_dispatch(
                    &self.intermediates[..self.intermediate_len],
                    self.ignored,
                    byte,
                );
                self.state = State::Text;
            }
            _ => {}
        }
    }

    fn header<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        // A first byte other than a private marker or `!` (or a control, DEL or high byte, which
        // leave the state as it is) makes the sequence a plain CSI: discard it for a performer
        // that ignores those.
        if !P::OBSERVES_PLAIN_CSI
            && self.state == State::CsiStart
            && (0x20..=0x7e).contains(&byte)
            && !matches!(byte, b'?' | b'!' | b'<' | b'=' | b'>')
        {
            self.state = if byte >= 0x40 {
                State::Text
            } else {
                State::CsiDiscard
            };
            return;
        }
        let dcs = matches!(
            self.state,
            State::DcsStart | State::DcsNumbers | State::DcsCollect
        );
        let collecting = matches!(self.state, State::CsiCollect | State::DcsCollect);
        let entry = matches!(self.state, State::CsiStart | State::DcsStart);
        match byte {
            0x00..=0x1f => {
                if !dcs {
                    performer.execute(byte);
                }
            }
            0x20..=0x2f => {
                self.collect(byte);
                self.state = if dcs {
                    State::DcsCollect
                } else {
                    State::CsiCollect
                };
            }
            0x30..=0x3f => {
                if collecting || (byte >= 0x3c && !entry) {
                    self.state = if dcs {
                        State::DcsDiscard
                    } else {
                        State::CsiDiscard
                    };
                } else if byte >= 0x3c {
                    self.collect(byte);
                    self.state = if dcs {
                        State::DcsNumbers
                    } else {
                        State::CsiNumbers
                    };
                } else {
                    self.parameter(byte);
                    self.state = if dcs {
                        State::DcsNumbers
                    } else {
                        State::CsiNumbers
                    };
                }
            }
            0x40..=0x7e => {
                self.finish_header();
                let intermediates = &self.intermediates[..self.intermediate_len];
                if dcs {
                    let action = char::from(byte);
                    if P::STREAMS_DCS
                        && performer.stream_dcs(&self.params, intermediates, self.ignored, action)
                    {
                        self.stream_start = self.sequence_start;
                        self.state = State::Stream(StreamedString::Dcs);
                        performer.string_start(StreamedString::Dcs);
                    } else {
                        performer.hook(&self.params, intermediates, self.ignored, action);
                        self.state = State::DcsData;
                    }
                } else {
                    performer.csi_dispatch(
                        &self.params,
                        intermediates,
                        self.ignored,
                        char::from(byte),
                    );
                    self.state = State::Text;
                }
            }
            _ => {}
        }
    }

    fn text<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x1f | 0x80..=0x9f => performer.execute(byte),
            0x20..=0x7f => performer.print(char::from(byte)),
            0xc2..=0xf4 => {
                self.utf8[0] = byte;
                self.utf8_len = 1;
                self.utf8_expected = if byte < 0xe0 {
                    2
                } else if byte < 0xf0 {
                    3
                } else {
                    4
                };
            }
            _ => performer.print('\u{fffd}'),
        }
    }

    // Reject overlong forms, surrogates and values beyond Unicode before
    // accepting their second byte. On failure reprocess the offending byte.
    fn continue_utf8<P: Perform>(&mut self, performer: &mut P, byte: u8) -> bool {
        let first = self.utf8[0];
        let valid = (0x80..=0xbf).contains(&byte)
            && (self.utf8_len != 1
                || match first {
                    0xe0 => byte >= 0xa0,
                    0xed => byte <= 0x9f,
                    0xf0 => byte >= 0x90,
                    0xf4 => byte <= 0x8f,
                    _ => true,
                });
        if !valid {
            self.utf8_len = 0;
            performer.print('\u{fffd}');
            return false;
        }
        self.utf8[self.utf8_len] = byte;
        self.utf8_len += 1;
        if self.utf8_len == self.utf8_expected {
            if let Ok(text) = std::str::from_utf8(&self.utf8[..self.utf8_len])
                && let Some(character) = text.chars().next()
            {
                if ('\u{80}'..='\u{9f}').contains(&character) {
                    // A UTF-8 encoded C1 is a control too, not printable text.
                    if let Ok(control) = u8::try_from(u32::from(character)) {
                        performer.execute(control);
                    }
                } else {
                    performer.print(character);
                }
            }
            self.utf8_len = 0;
        }
        true
    }
}

#[cfg(test)]
mod scan_tests {
    use super::printable_ascii;

    /// The run ends where looking at each byte ends it, for every pair of bytes at every place in
    /// a word and in the bytes left over.
    #[test]
    fn printable_ascii_ends_where_each_byte_says() {
        let by_byte = |bytes: &[u8]| {
            bytes
                .iter()
                .take_while(|byte| (0x20..=0x7e).contains(*byte))
                .count()
        };
        for len in 0..27 {
            for at in 0..len {
                for first in 0..=u8::MAX {
                    for second in [0, 0x1b, 0x1f, 0x20, 0x7e, 0x7f, 0x80, 0xff] {
                        let mut bytes = vec![b'~'; len];
                        bytes[at] = first;
                        if let Some(next) = bytes.get_mut(at + 1) {
                            *next = second;
                        }
                        assert_eq!(printable_ascii(&bytes), by_byte(&bytes), "{bytes:02x?}");
                    }
                }
            }
        }
    }
}
