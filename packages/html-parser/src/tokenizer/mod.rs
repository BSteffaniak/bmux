//! The HTML tokenizer (HTML §13.2.5).
//!
//! The tokenizer is a resumable state machine over a newline-normalized character buffer.
//! Input arrives in pieces through [`Tokenizer::feed`]; [`Tokenizer::run`] processes as much
//! as it can and returns when it needs more input, when a script must run, or at the end.
//! Tokens go to a [`TokenSink`] (the tree builder, or a test collector), which can switch the
//! tokenizer's state and pause it.
//!
//! Runs of ordinary characters are scanned a byte at a time and copied as slices, so the hot
//! path does not allocate per character; token buffers are reused between tokens.

mod char_ref;
mod entities;
mod errors;

use std::collections::BTreeSet;
use std::mem;

use crate::types::{AttrName, Attribute, ParseError, Position};

pub use char_ref::NAMED_ENTITY_COUNT;

/// A tokenizer state (HTML §13.2.5.1 – §13.2.5.84).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)] // Each variant is the state of the same name in the standard.
pub enum State {
    Data,
    Rcdata,
    Rawtext,
    ScriptData,
    Plaintext,
    TagOpen,
    EndTagOpen,
    TagName,
    RcdataLessThanSign,
    RcdataEndTagOpen,
    RcdataEndTagName,
    RawtextLessThanSign,
    RawtextEndTagOpen,
    RawtextEndTagName,
    ScriptDataLessThanSign,
    ScriptDataEndTagOpen,
    ScriptDataEndTagName,
    ScriptDataEscapeStart,
    ScriptDataEscapeStartDash,
    ScriptDataEscaped,
    ScriptDataEscapedDash,
    ScriptDataEscapedDashDash,
    ScriptDataEscapedLessThanSign,
    ScriptDataEscapedEndTagOpen,
    ScriptDataEscapedEndTagName,
    ScriptDataDoubleEscapeStart,
    ScriptDataDoubleEscaped,
    ScriptDataDoubleEscapedDash,
    ScriptDataDoubleEscapedDashDash,
    ScriptDataDoubleEscapedLessThanSign,
    ScriptDataDoubleEscapeEnd,
    BeforeAttributeName,
    AttributeName,
    AfterAttributeName,
    BeforeAttributeValue,
    AttributeValueDoubleQuoted,
    AttributeValueSingleQuoted,
    AttributeValueUnquoted,
    AfterAttributeValueQuoted,
    SelfClosingStartTag,
    BogusComment,
    MarkupDeclarationOpen,
    CommentStart,
    CommentStartDash,
    Comment,
    CommentLessThanSign,
    CommentLessThanSignBang,
    CommentLessThanSignBangDash,
    CommentLessThanSignBangDashDash,
    CommentEndDash,
    CommentEnd,
    CommentEndBang,
    Doctype,
    BeforeDoctypeName,
    DoctypeName,
    AfterDoctypeName,
    AfterDoctypePublicKeyword,
    BeforeDoctypePublicIdentifier,
    DoctypePublicIdentifierDoubleQuoted,
    DoctypePublicIdentifierSingleQuoted,
    AfterDoctypePublicIdentifier,
    BetweenDoctypePublicAndSystemIdentifiers,
    AfterDoctypeSystemKeyword,
    BeforeDoctypeSystemIdentifier,
    DoctypeSystemIdentifierDoubleQuoted,
    DoctypeSystemIdentifierSingleQuoted,
    AfterDoctypeSystemIdentifier,
    BogusDoctype,
    CdataSection,
    CdataSectionBracket,
    CdataSectionEnd,
    ProcessingInstructionOpen,
    ProcessingInstructionTarget,
    AfterProcessingInstructionTarget,
    ProcessingInstructionData,
    ProcessingInstructionQuestionable,
    CharacterReference,
    NamedCharacterReference,
    AmbiguousAmpersand,
    NumericCharacterReference,
    HexadecimalCharacterReferenceStart,
    HexadecimalCharacterReference,
    DecimalCharacterReference,
    NumericCharacterReferenceEnd,
}

/// Start or end tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagKind {
    /// A start tag.
    Start,
    /// An end tag.
    End,
}

/// A start or end tag token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    /// Start or end.
    pub kind: TagKind,
    /// The lowercase tag name.
    pub name: String,
    /// The self-closing flag.
    pub self_closing: bool,
    /// Attributes in source order, duplicates removed.
    pub attrs: Vec<Attribute>,
}

impl Tag {
    /// The value of the attribute `name` (in no namespace).
    #[must_use]
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|attr| attr.name.prefix.is_none() && attr.name.local == name)
            .map(|attr| attr.value.as_str())
    }
}

/// A DOCTYPE token. Missing identifiers are `None`, distinct from empty strings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Doctype {
    /// The name.
    pub name: Option<String>,
    /// The public identifier.
    pub public_id: Option<String>,
    /// The system identifier.
    pub system_id: Option<String>,
    /// The force-quirks flag.
    pub force_quirks: bool,
}

/// A token the tokenizer emits.
#[derive(Debug, PartialEq, Eq)]
pub enum Token<'a> {
    /// A DOCTYPE.
    Doctype(Doctype),
    /// A start or end tag.
    Tag(Tag),
    /// A comment's data.
    Comment(&'a str),
    /// A processing instruction (`<?target data?>`).
    ProcessingInstruction {
        /// The target.
        target: &'a str,
        /// The data.
        data: &'a str,
    },
    /// A run of characters, never containing U+0000.
    Characters(&'a str),
    /// A U+0000 character (in the data and CDATA section states; elsewhere the tokenizer
    /// replaces it with U+FFFD).
    NullCharacter,
    /// The end of the input.
    Eof,
}

/// What a [`TokenSink`] asks the tokenizer to do after a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkResult {
    /// Keep going.
    Continue,
    /// Switch to a state (RCDATA, RAWTEXT, script data, PLAINTEXT) and keep going.
    SwitchTo(State),
    /// Stop: a script must run before parsing continues ([`Tokenizer::run`] returns
    /// [`RunResult::Script`]).
    Pause,
}

/// Receives tokens and parse errors from a [`Tokenizer`].
pub trait TokenSink {
    /// Handle a token. `position` is where the tokenizer is (the token's last character) when
    /// position tracking is enabled, otherwise the default position.
    fn process_token(&mut self, token: Token<'_>, position: Position) -> SinkResult;

    /// Whether there is an adjusted current node outside the HTML namespace (CDATA sections
    /// are only recognised in foreign content).
    fn adjusted_current_node_in_foreign_content(&self) -> bool {
        false
    }

    /// A tokenizer parse error.
    fn parse_error(&mut self, error: ParseError) {
        let _ = error;
    }
}

/// Tokenizer options.
#[derive(Debug, Clone)]
pub struct TokenizerOpts {
    /// Track line and column positions and report the input-stream errors (controls,
    /// noncharacters). Costs a little speed; off by default.
    pub exact_errors: bool,
    /// The state to start in (RCDATA, RAWTEXT, ... for fragment parsing and tests).
    pub initial_state: State,
    /// The tag name of the last start tag, for *appropriate end tag* checks in tests and
    /// fragment parsing.
    pub last_start_tag: Option<String>,
}

impl Default for TokenizerOpts {
    fn default() -> Self {
        Self {
            exact_errors: false,
            initial_state: State::Data,
            last_start_tag: None,
        }
    }
}

/// Why [`Tokenizer::run`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunResult {
    /// Every buffered character was processed; feed more (or call [`Tokenizer::end`]).
    NeedInput,
    /// The sink paused for a script. Call [`Tokenizer::run`] again to continue.
    Script,
    /// The end-of-file token was emitted.
    Done,
}

/// The outcome of one state-machine step.
enum Step {
    Continue,
    Suspend,
    Pause,
    Done,
}

/// The next input character.
enum Next {
    Char(char),
    Eof,
    Suspend,
}

/// Bytes at which a fast scan must stop. Bit 0: data state, 1: RCDATA, 2: RAWTEXT / script
/// data, 3: PLAINTEXT, 4: double-quoted attribute value, 5: single-quoted, 6: unquoted, 7:
/// comment.
static STOP: [u8; 256] = build_stop_table();

const STOP_DATA: u8 = 1;
const STOP_RCDATA: u8 = 1 << 1;
const STOP_RAWTEXT: u8 = 1 << 2;
const STOP_PLAINTEXT: u8 = 1 << 3;
const STOP_ATTR_DOUBLE: u8 = 1 << 4;
const STOP_ATTR_SINGLE: u8 = 1 << 5;
const STOP_ATTR_UNQUOTED: u8 = 1 << 6;
const STOP_COMMENT: u8 = 1 << 7;

const fn build_stop_table() -> [u8; 256] {
    let mut table = [0_u8; 256];
    let all = 0xFF;
    table[0] = all;
    table[b'&' as usize] |=
        STOP_DATA | STOP_RCDATA | STOP_ATTR_DOUBLE | STOP_ATTR_SINGLE | STOP_ATTR_UNQUOTED;
    table[b'<' as usize] |=
        STOP_DATA | STOP_RCDATA | STOP_RAWTEXT | STOP_ATTR_UNQUOTED | STOP_COMMENT;
    table[b'"' as usize] |= STOP_ATTR_DOUBLE | STOP_ATTR_UNQUOTED;
    table[b'\'' as usize] |= STOP_ATTR_SINGLE | STOP_ATTR_UNQUOTED;
    table[b'>' as usize] |= STOP_ATTR_UNQUOTED;
    table[b'=' as usize] |= STOP_ATTR_UNQUOTED;
    table[b'`' as usize] |= STOP_ATTR_UNQUOTED;
    table[b'\t' as usize] |= STOP_ATTR_UNQUOTED;
    table[b'\n' as usize] |= STOP_ATTR_UNQUOTED;
    table[0x0C] |= STOP_ATTR_UNQUOTED;
    table[b' ' as usize] |= STOP_ATTR_UNQUOTED;
    table[b'-' as usize] |= STOP_COMMENT;
    table[b'\r' as usize] = all;
    table
}

/// Bytes that may start a character the input-stream checks report (controls,
/// noncharacters): ASCII controls other than whitespace, DEL, and lead bytes of C1 controls
/// (0xC2) and noncharacters (0xEF, 0xF0..=0xF4).
const fn needs_input_check(byte: u8) -> bool {
    matches!(byte, 0x01..=0x08 | 0x0B | 0x0E..=0x1F | 0x7F | 0xC2 | 0xEF | 0xF0..=0xF4)
}

/// The HTML tokenizer.
// The flags mirror the standard's tokenizer state (EOF, reconsume, ...); folding them into an
// enum would obscure that correspondence.
#[allow(clippy::struct_excessive_bools)]
pub struct Tokenizer<S> {
    /// The token sink.
    pub sink: S,
    exact_errors: bool,
    state: State,
    return_state: State,
    input: String,
    pos: usize,
    eof: bool,
    done: bool,
    reconsume: bool,
    cur_char: Option<char>,
    cur_start: usize,
    last_was_cr: bool,
    /// Pending character data, flushed before any other token.
    text: String,
    // The tag under construction.
    tag_kind: TagKind,
    tag_name: String,
    self_closing: bool,
    attrs: Vec<Attribute>,
    attr_name: String,
    attr_value: String,
    has_attr: bool,
    attr_duplicate: bool,
    /// The names of the first `attrs`, once a tag has many.
    attr_names: BTreeSet<String>,
    last_start_tag: String,
    comment: String,
    doctype: Doctype,
    pi_target: String,
    pi_data: String,
    temp: String,
    char_ref_code: u32,
    // Position tracking: the line and column of the character at `ck_pos`.
    ck_pos: usize,
    ck_line: u32,
    ck_col: u32,
    /// Input-stream checks already ran for characters before this offset.
    checked_until: usize,
    /// Where the current processing instruction token was created; EOF errors inside it are
    /// reported there.
    pi_start: usize,
    lines: Lines,
}

/// The line breaks of the source up to a place, counted when asked for.
#[derive(Debug, Clone, Copy, Default)]
struct Lines {
    /// Those before `counted`, without those of inserted text.
    breaks: usize,
    /// An offset in the input.
    counted: usize,
    /// Where the text that was inserted last ends in the input.
    inserted: usize,
}

impl Lines {
    fn count(&mut self, input: &str, to: usize) {
        let from = self.counted.max(self.inserted);
        if let Some(text) = input.get(from..to) {
            self.breaks += text.bytes().filter(|&byte| byte == b'\n').count();
        }
        self.counted = self.counted.max(to);
    }

    /// `length` bytes were inserted at `at`.
    const fn insert(&mut self, at: usize, length: usize) {
        self.inserted = if at < self.inserted {
            self.inserted + length
        } else {
            at + length
        };
    }

    /// The input lost its first `bytes`.
    const fn drain(&mut self, bytes: usize) {
        self.counted = self.counted.saturating_sub(bytes);
        self.inserted = self.inserted.saturating_sub(bytes);
    }
}

impl<S: TokenSink> Tokenizer<S> {
    /// A tokenizer sending tokens to `sink`.
    #[must_use]
    pub fn new(sink: S, opts: TokenizerOpts) -> Self {
        Self {
            sink,
            exact_errors: opts.exact_errors,
            state: opts.initial_state,
            return_state: State::Data,
            input: String::new(),
            pos: 0,
            eof: false,
            done: false,
            reconsume: false,
            cur_char: None,
            cur_start: 0,
            last_was_cr: false,
            text: String::new(),
            tag_kind: TagKind::Start,
            tag_name: String::new(),
            self_closing: false,
            attrs: Vec::new(),
            attr_name: String::new(),
            attr_value: String::new(),
            has_attr: false,
            attr_duplicate: false,
            attr_names: BTreeSet::new(),
            last_start_tag: opts.last_start_tag.unwrap_or_default(),
            comment: String::new(),
            doctype: Doctype::default(),
            pi_target: String::new(),
            pi_data: String::new(),
            temp: String::new(),
            char_ref_code: 0,
            ck_pos: 0,
            ck_line: 1,
            ck_col: 1,
            checked_until: 0,
            pi_start: 0,
            lines: Lines::default(),
        }
    }

    /// The current state.
    #[must_use]
    pub const fn state(&self) -> State {
        self.state
    }

    /// Switch state (the tree builder does this for RCDATA / RAWTEXT / script data /
    /// PLAINTEXT elements).
    pub const fn set_state(&mut self, state: State) {
        self.state = state;
    }

    /// Whether the end-of-file token has been emitted.
    #[must_use]
    pub const fn is_done(&self) -> bool {
        self.done
    }

    /// Append input characters. Newlines are normalized (CR LF and CR become LF) here, so a
    /// CR at the end of one piece and an LF at the start of the next still form one newline.
    pub fn feed(&mut self, chunk: &str) {
        self.compact();
        self.input.reserve(chunk.len());
        append_normalized(&mut self.input, chunk, &mut self.last_was_cr);
    }

    /// Insert characters at the insertion point (just before the next unconsumed character),
    /// as `document.write()` does while a script runs.
    pub fn insert(&mut self, chunk: &str) {
        let mut normalized = String::with_capacity(chunk.len());
        let mut last_was_cr = false;
        append_normalized(&mut normalized, chunk, &mut last_was_cr);
        if self.reconsume {
            // The current character has not really been consumed yet.
            self.reconsume = false;
            self.pos = self.cur_start;
        }
        self.lines.count(&self.input, self.pos);
        self.input.insert_str(self.pos, &normalized);
        self.lines.insert(self.pos, normalized.len());
    }

    /// The line of the source, counted from 1, that the tokenizer is on. `None` inside text that
    /// was inserted. Each part of the source is counted once.
    pub fn line(&mut self) -> Option<u32> {
        if self.lines.inserted > 0 && self.pos <= self.lines.inserted {
            return None;
        }
        self.lines.count(&self.input, self.pos);
        u32::try_from(self.lines.breaks + 1).ok()
    }

    /// Mark the end of the input; the next [`Tokenizer::run`] finishes tokenizing.
    pub const fn end(&mut self) {
        self.eof = true;
    }

    /// Process buffered input until more input is needed, a script must run, or the input
    /// ends.
    pub fn run(&mut self) -> RunResult {
        if self.done {
            return RunResult::Done;
        }
        loop {
            match self.step() {
                Step::Continue => {}
                Step::Suspend => {
                    self.flush_text();
                    return RunResult::NeedInput;
                }
                Step::Pause => return RunResult::Script,
                Step::Done => {
                    self.done = true;
                    return RunResult::Done;
                }
            }
        }
    }

    /// Drop consumed input so the buffer does not grow without bound.
    fn compact(&mut self) {
        let keep_from = if self.reconsume {
            self.cur_start
        } else {
            self.pos
        };
        if keep_from < 4096 || keep_from * 2 < self.input.len() {
            return;
        }
        if self.exact_errors {
            self.position_at(keep_from);
        }
        self.lines.count(&self.input, keep_from);
        self.input.drain(..keep_from);
        self.lines.drain(keep_from);
        self.pos -= keep_from;
        self.cur_start = self.cur_start.saturating_sub(keep_from);
        self.ck_pos = self.ck_pos.saturating_sub(keep_from);
        self.checked_until = self.checked_until.saturating_sub(keep_from);
    }

    /// The line and column of the character starting at byte `offset` (or of the end).
    fn position_at(&mut self, offset: usize) -> Position {
        if offset >= self.ck_pos {
            let end = offset.min(self.input.len());
            for ch in self.input[self.ck_pos..end].chars() {
                if ch == '\n' {
                    self.ck_line += 1;
                    self.ck_col = 1;
                } else {
                    self.ck_col += u32::try_from(ch.len_utf16()).unwrap_or(1);
                }
            }
            self.ck_pos = end;
        }
        Position {
            line: self.ck_line,
            column: self.ck_col,
        }
    }

    fn current_position(&mut self) -> Position {
        if self.exact_errors {
            self.position_at(self.cur_start)
        } else {
            Position::default()
        }
    }

    fn error(&mut self, code: &'static str) {
        let position = self.current_position();
        self.sink.parse_error(ParseError { code, position });
    }

    /// An error located at the next input character rather than the current one.
    fn error_at_next(&mut self, code: &'static str) {
        let position = if self.exact_errors {
            self.position_at(self.pos)
        } else {
            Position::default()
        };
        self.sink.parse_error(ParseError { code, position });
    }

    fn check_input_char(&mut self, ch: char) {
        let code = u32::from(ch);
        let is_control = (code < 0x20 && !matches!(ch, '\t' | '\n' | '\x0C' | '\r' | '\0'))
            || (0x7F..=0x9F).contains(&code);
        if is_control {
            self.error("control-character-in-input-stream");
        } else if is_noncharacter(code) {
            self.error("noncharacter-in-input-stream");
        }
    }

    fn next_char(&mut self) -> Next {
        if self.reconsume {
            self.reconsume = false;
            return self.cur_char.map_or(Next::Eof, Next::Char);
        }
        let bytes = self.input.as_bytes();
        if let Some(&byte) = bytes.get(self.pos) {
            let ch = if byte < 0x80 {
                char::from(byte)
            } else {
                self.input[self.pos..].chars().next().unwrap_or('\u{FFFD}')
            };
            self.cur_start = self.pos;
            self.pos += ch.len_utf8();
            self.cur_char = Some(ch);
            if self.exact_errors
                && !(0x20..0x7F).contains(&byte)
                && self.cur_start >= self.checked_until
            {
                self.check_input_char(ch);
            }
            Next::Char(ch)
        } else if self.eof {
            self.cur_start = self.input.len();
            self.cur_char = None;
            Next::Eof
        } else {
            Next::Suspend
        }
    }

    /// Reconsume the current character in `state`.
    const fn reconsume_in(&mut self, state: State) {
        self.reconsume = true;
        self.state = state;
    }

    /// Scan a run of characters that need no special handling in a state, starting at the
    /// next input character, and return it as a byte range.
    fn scan_run(&mut self, mask: u8) -> (usize, usize) {
        if self.reconsume {
            return (self.pos, self.pos);
        }
        let bytes = self.input.as_bytes();
        let start = self.pos;
        let mut end = start;
        if self.exact_errors {
            while let Some(&byte) = bytes.get(end) {
                if STOP[usize::from(byte)] & mask != 0 || needs_input_check(byte) {
                    break;
                }
                end += 1;
            }
        } else {
            while let Some(&byte) = bytes.get(end) {
                if STOP[usize::from(byte)] & mask != 0 {
                    break;
                }
                end += 1;
            }
        }
        // Never split a UTF-8 sequence (stop bytes are ASCII or lead bytes).
        while !self.input.is_char_boundary(end) {
            end -= 1;
        }
        self.pos = end;
        (start, end)
    }

    // ----- emitting -----

    fn emit_char(&mut self, ch: char) {
        self.text.push(ch);
    }

    fn emit_str(&mut self, s: &str) {
        self.text.push_str(s);
    }

    fn flush_text(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let position = if self.exact_errors {
            self.position_at(self.cur_start)
        } else {
            Position::default()
        };
        let _ = self
            .sink
            .process_token(Token::Characters(&self.text), position);
        self.text.clear();
    }

    const fn apply(&mut self, result: SinkResult) -> Step {
        match result {
            SinkResult::Continue => Step::Continue,
            SinkResult::SwitchTo(state) => {
                self.state = state;
                Step::Continue
            }
            SinkResult::Pause => Step::Pause,
        }
    }

    fn emit_token(&mut self, token: Token<'_>) -> Step {
        let position = self.current_position();
        let result = self.sink.process_token(token, position);
        self.apply(result)
    }

    fn emit_null(&mut self) -> Step {
        self.flush_text();
        self.emit_token(Token::NullCharacter)
    }

    fn emit_eof(&mut self) -> Step {
        self.flush_text();
        let _ = self.emit_token(Token::Eof);
        Step::Done
    }

    fn create_tag(&mut self, kind: TagKind) {
        self.tag_kind = kind;
        self.tag_name.clear();
        self.self_closing = false;
        self.attrs.clear();
        self.attr_names.clear();
        self.has_attr = false;
    }

    fn start_attribute(&mut self) {
        self.finish_attribute();
        self.attr_name.clear();
        self.attr_value.clear();
        self.has_attr = true;
        self.attr_duplicate = false;
    }

    /// Called when leaving the attribute name state.
    fn check_duplicate_attribute(&mut self) {
        const FEW: usize = 32;
        let is_duplicate = if self.attrs.len() <= FEW {
            self.attrs
                .iter()
                .any(|attr| attr.name.local == self.attr_name)
        } else {
            let new = self.attrs[self.attr_names.len()..].iter();
            self.attr_names
                .extend(new.map(|attr| attr.name.local.clone()));
            self.attr_names.contains(&self.attr_name)
        };
        if is_duplicate {
            self.error("duplicate-attribute");
            self.attr_duplicate = true;
        }
    }

    fn finish_attribute(&mut self) {
        if !self.has_attr {
            return;
        }
        self.has_attr = false;
        if self.attr_duplicate {
            return;
        }
        self.attrs.push(Attribute {
            name: AttrName::plain(mem::take(&mut self.attr_name)),
            value: mem::take(&mut self.attr_value),
        });
    }

    fn emit_tag(&mut self) -> Step {
        self.finish_attribute();
        self.flush_text();
        if self.tag_kind == TagKind::End {
            if !self.attrs.is_empty() {
                self.error("end-tag-with-attributes");
            }
            if self.self_closing {
                self.error("end-tag-with-trailing-solidus");
            }
        } else {
            self.last_start_tag.clear();
            self.last_start_tag.push_str(&self.tag_name);
        }
        let tag = Tag {
            kind: self.tag_kind,
            name: mem::take(&mut self.tag_name),
            self_closing: self.self_closing,
            attrs: mem::take(&mut self.attrs),
        };
        self.emit_token(Token::Tag(tag))
    }

    fn emit_comment(&mut self) -> Step {
        self.flush_text();
        let position = self.current_position();
        let result = self
            .sink
            .process_token(Token::Comment(&self.comment), position);
        self.apply(result)
    }

    fn emit_doctype(&mut self) -> Step {
        self.flush_text();
        let doctype = mem::take(&mut self.doctype);
        self.emit_token(Token::Doctype(doctype))
    }

    fn emit_pi(&mut self) -> Step {
        self.flush_text();
        let position = self.current_position();
        let result = self.sink.process_token(
            Token::ProcessingInstruction {
                target: &self.pi_target,
                data: &self.pi_data,
            },
            position,
        );
        self.apply(result)
    }

    fn is_appropriate_end_tag(&self) -> bool {
        !self.last_start_tag.is_empty() && self.tag_name == self.last_start_tag
    }

    const fn char_ref_in_attribute(&self) -> bool {
        matches!(
            self.return_state,
            State::AttributeValueDoubleQuoted
                | State::AttributeValueSingleQuoted
                | State::AttributeValueUnquoted
        )
    }

    fn flush_char_ref(&mut self) {
        if self.char_ref_in_attribute() {
            self.attr_value.push_str(&self.temp);
        } else {
            self.text.push_str(&self.temp);
        }
    }

    /// Whether the input from the next character starts with `pattern` (ASCII
    /// case-insensitively when `ci`). `None` when more input is needed to tell.
    fn lookahead(&self, from: usize, pattern: &str, ci: bool) -> Option<bool> {
        let available = &self.input.as_bytes()[from.min(self.input.len())..];
        let n = pattern.len().min(available.len());
        let matches = if ci {
            available[..n].eq_ignore_ascii_case(&pattern.as_bytes()[..n])
        } else {
            available[..n] == pattern.as_bytes()[..n]
        };
        if !matches {
            return Some(false);
        }
        if n == pattern.len() {
            Some(true)
        } else if self.eof {
            Some(false)
        } else {
            None
        }
    }

    /// The end of an "end tag name" state shared by RCDATA, RAWTEXT, script data and escaped
    /// script data: emit `</` and the buffer and reconsume in `fallback`.
    fn end_tag_name_anything_else(&mut self, fallback: State) {
        self.text.push_str("</");
        let temp = mem::take(&mut self.temp);
        self.text.push_str(&temp);
        self.temp = temp;
        self.reconsume_in(fallback);
    }

    /// The shared body of the RCDATA / RAWTEXT / script data (escaped) end tag name states.
    fn end_tag_name_state(&mut self, fallback: State) -> Step {
        let c = match self.next_char() {
            Next::Char(c) => Some(c),
            Next::Eof => None,
            Next::Suspend => return Step::Suspend,
        };
        match c {
            Some('\t' | '\n' | '\x0C' | ' ') if self.is_appropriate_end_tag() => {
                self.state = State::BeforeAttributeName;
            }
            Some('/') if self.is_appropriate_end_tag() => {
                self.state = State::SelfClosingStartTag;
            }
            Some('>') if self.is_appropriate_end_tag() => {
                self.state = State::Data;
                return self.emit_tag();
            }
            Some(c) if c.is_ascii_alphabetic() => {
                self.tag_name.push(c.to_ascii_lowercase());
                self.temp.push(c);
            }
            _ => self.end_tag_name_anything_else(fallback),
        }
        Step::Continue
    }

    /// Fast path for the text states: copy a run of ordinary characters.
    fn text_run(&mut self, mask: u8) {
        let (start, end) = self.scan_run(mask);
        if end > start {
            let (text, input) = (&mut self.text, &self.input);
            text.push_str(&input[start..end]);
        }
    }

    #[allow(clippy::too_many_lines)] // One arm per tokenizer state, as in the standard.
    #[allow(clippy::cognitive_complexity)]
    // States with one interesting character keep the standard's "consume, then switch" shape.
    #[allow(clippy::single_match_else)]
    fn step(&mut self) -> Step {
        macro_rules! get {
            () => {
                match self.next_char() {
                    Next::Char(c) => Some(c),
                    Next::Eof => None,
                    Next::Suspend => return Step::Suspend,
                }
            };
        }
        match self.state {
            State::Data => {
                self.text_run(STOP_DATA);
                match get!() {
                    Some('&') => {
                        self.return_state = State::Data;
                        self.state = State::CharacterReference;
                    }
                    Some('<') => self.state = State::TagOpen,
                    Some('\0') => {
                        self.error("unexpected-null-character");
                        return self.emit_null();
                    }
                    None => return self.emit_eof(),
                    Some(c) => self.emit_char(c),
                }
            }
            State::Rcdata => {
                self.text_run(STOP_RCDATA);
                match get!() {
                    Some('&') => {
                        self.return_state = State::Rcdata;
                        self.state = State::CharacterReference;
                    }
                    Some('<') => self.state = State::RcdataLessThanSign,
                    Some('\0') => {
                        self.error("unexpected-null-character");
                        self.emit_char('\u{FFFD}');
                    }
                    None => return self.emit_eof(),
                    Some(c) => self.emit_char(c),
                }
            }
            State::Rawtext | State::ScriptData => {
                self.text_run(STOP_RAWTEXT);
                match get!() {
                    Some('<') => {
                        self.state = if self.state == State::Rawtext {
                            State::RawtextLessThanSign
                        } else {
                            State::ScriptDataLessThanSign
                        };
                    }
                    Some('\0') => {
                        self.error("unexpected-null-character");
                        self.emit_char('\u{FFFD}');
                    }
                    None => return self.emit_eof(),
                    Some(c) => self.emit_char(c),
                }
            }
            State::Plaintext => {
                self.text_run(STOP_PLAINTEXT);
                match get!() {
                    Some('\0') => {
                        self.error("unexpected-null-character");
                        self.emit_char('\u{FFFD}');
                    }
                    None => return self.emit_eof(),
                    Some(c) => self.emit_char(c),
                }
            }
            State::TagOpen => match get!() {
                Some('!') => self.state = State::MarkupDeclarationOpen,
                Some('/') => self.state = State::EndTagOpen,
                Some(c) if c.is_ascii_alphabetic() => {
                    self.create_tag(TagKind::Start);
                    self.reconsume_in(State::TagName);
                }
                Some('?') => {
                    self.temp.clear();
                    self.state = State::ProcessingInstructionOpen;
                }
                None => {
                    self.error("eof-before-tag-name");
                    self.emit_char('<');
                    return self.emit_eof();
                }
                Some(_) => {
                    self.error("invalid-first-character-of-tag-name");
                    self.emit_char('<');
                    self.reconsume_in(State::Data);
                }
            },
            State::EndTagOpen => match get!() {
                Some(c) if c.is_ascii_alphabetic() => {
                    self.create_tag(TagKind::End);
                    self.reconsume_in(State::TagName);
                }
                Some('>') => {
                    self.error("missing-end-tag-name");
                    self.state = State::Data;
                }
                None => {
                    self.error("eof-before-tag-name");
                    self.emit_str("</");
                    return self.emit_eof();
                }
                Some(_) => {
                    self.error("invalid-first-character-of-tag-name");
                    self.comment.clear();
                    self.reconsume_in(State::BogusComment);
                }
            },
            State::TagName => {
                if !self.reconsume {
                    // Fast path: lowercase ASCII letters and copy other name characters.
                    let bytes = self.input.as_bytes();
                    let mut end = self.pos;
                    while let Some(&byte) = bytes.get(end) {
                        if matches!(byte, b'\t' | b'\n' | 0x0C | b' ' | b'/' | b'>' | 0 | b'\r')
                            || (self.exact_errors && needs_input_check(byte))
                        {
                            break;
                        }
                        end += 1;
                    }
                    while !self.input.is_char_boundary(end) {
                        end -= 1;
                    }
                    let start = self.pos;
                    if end > start {
                        let (name, input) = (&mut self.tag_name, &self.input);
                        for ch in input[start..end].chars() {
                            name.push(ch.to_ascii_lowercase());
                        }
                        self.pos = end;
                    }
                }
                match get!() {
                    Some('\t' | '\n' | '\x0C' | ' ') => self.state = State::BeforeAttributeName,
                    Some('/') => self.state = State::SelfClosingStartTag,
                    Some('>') => {
                        self.state = State::Data;
                        return self.emit_tag();
                    }
                    Some('\0') => {
                        self.error("unexpected-null-character");
                        self.tag_name.push('\u{FFFD}');
                    }
                    None => {
                        self.error("eof-in-tag");
                        return self.emit_eof();
                    }
                    Some(c) => self.tag_name.push(c.to_ascii_lowercase()),
                }
            }
            State::RcdataLessThanSign => match get!() {
                Some('/') => {
                    self.temp.clear();
                    self.state = State::RcdataEndTagOpen;
                }
                _ => {
                    self.emit_char('<');
                    self.reconsume_in(State::Rcdata);
                }
            },
            State::RcdataEndTagOpen => match get!() {
                Some(c) if c.is_ascii_alphabetic() => {
                    self.create_tag(TagKind::End);
                    self.reconsume_in(State::RcdataEndTagName);
                }
                _ => {
                    self.emit_str("</");
                    self.reconsume_in(State::Rcdata);
                }
            },
            State::RcdataEndTagName => return self.end_tag_name_state(State::Rcdata),
            State::RawtextLessThanSign => match get!() {
                Some('/') => {
                    self.temp.clear();
                    self.state = State::RawtextEndTagOpen;
                }
                _ => {
                    self.emit_char('<');
                    self.reconsume_in(State::Rawtext);
                }
            },
            State::RawtextEndTagOpen => match get!() {
                Some(c) if c.is_ascii_alphabetic() => {
                    self.create_tag(TagKind::End);
                    self.reconsume_in(State::RawtextEndTagName);
                }
                _ => {
                    self.emit_str("</");
                    self.reconsume_in(State::Rawtext);
                }
            },
            State::RawtextEndTagName => return self.end_tag_name_state(State::Rawtext),
            State::ScriptDataLessThanSign => match get!() {
                Some('/') => {
                    self.temp.clear();
                    self.state = State::ScriptDataEndTagOpen;
                }
                Some('!') => {
                    self.state = State::ScriptDataEscapeStart;
                    self.emit_str("<!");
                }
                _ => {
                    self.emit_char('<');
                    self.reconsume_in(State::ScriptData);
                }
            },
            State::ScriptDataEndTagOpen => match get!() {
                Some(c) if c.is_ascii_alphabetic() => {
                    self.create_tag(TagKind::End);
                    self.reconsume_in(State::ScriptDataEndTagName);
                }
                _ => {
                    self.emit_str("</");
                    self.reconsume_in(State::ScriptData);
                }
            },
            State::ScriptDataEndTagName => return self.end_tag_name_state(State::ScriptData),
            State::ScriptDataEscapeStart => match get!() {
                Some('-') => {
                    self.state = State::ScriptDataEscapeStartDash;
                    self.emit_char('-');
                }
                _ => self.reconsume_in(State::ScriptData),
            },
            State::ScriptDataEscapeStartDash => match get!() {
                Some('-') => {
                    self.state = State::ScriptDataEscapedDashDash;
                    self.emit_char('-');
                }
                _ => self.reconsume_in(State::ScriptData),
            },
            State::ScriptDataEscaped => match get!() {
                Some('-') => {
                    self.state = State::ScriptDataEscapedDash;
                    self.emit_char('-');
                }
                Some('<') => self.state = State::ScriptDataEscapedLessThanSign,
                Some('\0') => {
                    self.error("unexpected-null-character");
                    self.emit_char('\u{FFFD}');
                }
                None => {
                    self.error("eof-in-script-html-comment-like-text");
                    return self.emit_eof();
                }
                Some(c) => self.emit_char(c),
            },
            State::ScriptDataEscapedDash => match get!() {
                Some('-') => {
                    self.state = State::ScriptDataEscapedDashDash;
                    self.emit_char('-');
                }
                Some('<') => self.state = State::ScriptDataEscapedLessThanSign,
                Some('\0') => {
                    self.error("unexpected-null-character");
                    self.state = State::ScriptDataEscaped;
                    self.emit_char('\u{FFFD}');
                }
                None => {
                    self.error("eof-in-script-html-comment-like-text");
                    return self.emit_eof();
                }
                Some(c) => {
                    self.state = State::ScriptDataEscaped;
                    self.emit_char(c);
                }
            },
            State::ScriptDataEscapedDashDash => match get!() {
                Some('-') => self.emit_char('-'),
                Some('<') => self.state = State::ScriptDataEscapedLessThanSign,
                Some('>') => {
                    self.state = State::ScriptData;
                    self.emit_char('>');
                }
                Some('\0') => {
                    self.error("unexpected-null-character");
                    self.state = State::ScriptDataEscaped;
                    self.emit_char('\u{FFFD}');
                }
                None => {
                    self.error("eof-in-script-html-comment-like-text");
                    return self.emit_eof();
                }
                Some(c) => {
                    self.state = State::ScriptDataEscaped;
                    self.emit_char(c);
                }
            },
            State::ScriptDataEscapedLessThanSign => match get!() {
                Some('/') => {
                    self.temp.clear();
                    self.state = State::ScriptDataEscapedEndTagOpen;
                }
                Some(c) if c.is_ascii_alphabetic() => {
                    self.temp.clear();
                    self.emit_char('<');
                    self.reconsume_in(State::ScriptDataDoubleEscapeStart);
                }
                _ => {
                    self.emit_char('<');
                    self.reconsume_in(State::ScriptDataEscaped);
                }
            },
            State::ScriptDataEscapedEndTagOpen => match get!() {
                Some(c) if c.is_ascii_alphabetic() => {
                    self.create_tag(TagKind::End);
                    self.reconsume_in(State::ScriptDataEscapedEndTagName);
                }
                _ => {
                    self.emit_str("</");
                    self.reconsume_in(State::ScriptDataEscaped);
                }
            },
            State::ScriptDataEscapedEndTagName => {
                return self.end_tag_name_state(State::ScriptDataEscaped);
            }
            State::ScriptDataDoubleEscapeStart => match get!() {
                Some(c @ ('\t' | '\n' | '\x0C' | ' ' | '/' | '>')) => {
                    self.state = if self.temp == "script" {
                        State::ScriptDataDoubleEscaped
                    } else {
                        State::ScriptDataEscaped
                    };
                    self.emit_char(c);
                }
                Some(c) if c.is_ascii_alphabetic() => {
                    self.temp.push(c.to_ascii_lowercase());
                    self.emit_char(c);
                }
                _ => self.reconsume_in(State::ScriptDataEscaped),
            },
            State::ScriptDataDoubleEscaped => match get!() {
                Some('-') => {
                    self.state = State::ScriptDataDoubleEscapedDash;
                    self.emit_char('-');
                }
                Some('<') => {
                    self.state = State::ScriptDataDoubleEscapedLessThanSign;
                    self.emit_char('<');
                }
                Some('\0') => {
                    self.error("unexpected-null-character");
                    self.emit_char('\u{FFFD}');
                }
                None => {
                    self.error("eof-in-script-html-comment-like-text");
                    return self.emit_eof();
                }
                Some(c) => self.emit_char(c),
            },
            State::ScriptDataDoubleEscapedDash => match get!() {
                Some('-') => {
                    self.state = State::ScriptDataDoubleEscapedDashDash;
                    self.emit_char('-');
                }
                Some('<') => {
                    self.state = State::ScriptDataDoubleEscapedLessThanSign;
                    self.emit_char('<');
                }
                Some('\0') => {
                    self.error("unexpected-null-character");
                    self.state = State::ScriptDataDoubleEscaped;
                    self.emit_char('\u{FFFD}');
                }
                None => {
                    self.error("eof-in-script-html-comment-like-text");
                    return self.emit_eof();
                }
                Some(c) => {
                    self.state = State::ScriptDataDoubleEscaped;
                    self.emit_char(c);
                }
            },
            State::ScriptDataDoubleEscapedDashDash => match get!() {
                Some('-') => self.emit_char('-'),
                Some('<') => {
                    self.state = State::ScriptDataDoubleEscapedLessThanSign;
                    self.emit_char('<');
                }
                Some('>') => {
                    self.state = State::ScriptData;
                    self.emit_char('>');
                }
                Some('\0') => {
                    self.error("unexpected-null-character");
                    self.state = State::ScriptDataDoubleEscaped;
                    self.emit_char('\u{FFFD}');
                }
                None => {
                    self.error("eof-in-script-html-comment-like-text");
                    return self.emit_eof();
                }
                Some(c) => {
                    self.state = State::ScriptDataDoubleEscaped;
                    self.emit_char(c);
                }
            },
            State::ScriptDataDoubleEscapedLessThanSign => match get!() {
                Some('/') => {
                    self.temp.clear();
                    self.state = State::ScriptDataDoubleEscapeEnd;
                    self.emit_char('/');
                }
                _ => self.reconsume_in(State::ScriptDataDoubleEscaped),
            },
            State::ScriptDataDoubleEscapeEnd => match get!() {
                Some(c @ ('\t' | '\n' | '\x0C' | ' ' | '/' | '>')) => {
                    self.state = if self.temp == "script" {
                        State::ScriptDataEscaped
                    } else {
                        State::ScriptDataDoubleEscaped
                    };
                    self.emit_char(c);
                }
                Some(c) if c.is_ascii_alphabetic() => {
                    self.temp.push(c.to_ascii_lowercase());
                    self.emit_char(c);
                }
                _ => self.reconsume_in(State::ScriptDataDoubleEscaped),
            },
            State::BeforeAttributeName => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ') => {}
                Some('/' | '>') | None => self.reconsume_in(State::AfterAttributeName),
                Some('=') => {
                    self.error("unexpected-equals-sign-before-attribute-name");
                    self.start_attribute();
                    self.attr_name.push('=');
                    self.state = State::AttributeName;
                }
                Some(_) => {
                    self.start_attribute();
                    self.reconsume_in(State::AttributeName);
                }
            },
            State::AttributeName => {
                if !self.reconsume {
                    let bytes = self.input.as_bytes();
                    let mut end = self.pos;
                    while let Some(&byte) = bytes.get(end) {
                        if matches!(
                            byte,
                            b'\t'
                                | b'\n'
                                | 0x0C
                                | b' '
                                | b'/'
                                | b'>'
                                | b'='
                                | 0
                                | b'"'
                                | b'\''
                                | b'<'
                                | b'\r'
                        ) || (self.exact_errors && needs_input_check(byte))
                        {
                            break;
                        }
                        end += 1;
                    }
                    while !self.input.is_char_boundary(end) {
                        end -= 1;
                    }
                    let start = self.pos;
                    if end > start {
                        let (name, input) = (&mut self.attr_name, &self.input);
                        for ch in input[start..end].chars() {
                            name.push(ch.to_ascii_lowercase());
                        }
                        self.pos = end;
                    }
                }
                match get!() {
                    Some('\t' | '\n' | '\x0C' | ' ' | '/' | '>') | None => {
                        self.check_duplicate_attribute();
                        self.reconsume_in(State::AfterAttributeName);
                    }
                    Some('=') => {
                        self.check_duplicate_attribute();
                        self.state = State::BeforeAttributeValue;
                    }
                    Some('\0') => {
                        self.error("unexpected-null-character");
                        self.attr_name.push('\u{FFFD}');
                    }
                    Some(c @ ('"' | '\'' | '<')) => {
                        self.error("unexpected-character-in-attribute-name");
                        self.attr_name.push(c);
                    }
                    Some(c) => self.attr_name.push(c.to_ascii_lowercase()),
                }
            }
            State::AfterAttributeName => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ') => {}
                Some('/') => self.state = State::SelfClosingStartTag,
                Some('=') => self.state = State::BeforeAttributeValue,
                Some('>') => {
                    self.state = State::Data;
                    return self.emit_tag();
                }
                None => {
                    self.error("eof-in-tag");
                    return self.emit_eof();
                }
                Some(_) => {
                    self.start_attribute();
                    self.reconsume_in(State::AttributeName);
                }
            },
            State::BeforeAttributeValue => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ') => {}
                Some('"') => self.state = State::AttributeValueDoubleQuoted,
                Some('\'') => self.state = State::AttributeValueSingleQuoted,
                Some('>') => {
                    self.error("missing-attribute-value");
                    self.state = State::Data;
                    return self.emit_tag();
                }
                _ => self.reconsume_in(State::AttributeValueUnquoted),
            },
            State::AttributeValueDoubleQuoted | State::AttributeValueSingleQuoted => {
                let double = self.state == State::AttributeValueDoubleQuoted;
                let (start, end) = self.scan_run(if double {
                    STOP_ATTR_DOUBLE
                } else {
                    STOP_ATTR_SINGLE
                });
                if end > start {
                    let (value, input) = (&mut self.attr_value, &self.input);
                    value.push_str(&input[start..end]);
                }
                match get!() {
                    Some('"') if double => self.state = State::AfterAttributeValueQuoted,
                    Some('\'') if !double => self.state = State::AfterAttributeValueQuoted,
                    Some('&') => {
                        self.return_state = self.state;
                        self.state = State::CharacterReference;
                    }
                    Some('\0') => {
                        self.error("unexpected-null-character");
                        self.attr_value.push('\u{FFFD}');
                    }
                    None => {
                        self.error("eof-in-tag");
                        return self.emit_eof();
                    }
                    Some(c) => self.attr_value.push(c),
                }
            }
            State::AttributeValueUnquoted => {
                let (start, end) = self.scan_run(STOP_ATTR_UNQUOTED);
                if end > start {
                    let (value, input) = (&mut self.attr_value, &self.input);
                    value.push_str(&input[start..end]);
                }
                match get!() {
                    Some('\t' | '\n' | '\x0C' | ' ') => self.state = State::BeforeAttributeName,
                    Some('&') => {
                        self.return_state = State::AttributeValueUnquoted;
                        self.state = State::CharacterReference;
                    }
                    Some('>') => {
                        self.state = State::Data;
                        return self.emit_tag();
                    }
                    Some('\0') => {
                        self.error("unexpected-null-character");
                        self.attr_value.push('\u{FFFD}');
                    }
                    Some(c @ ('"' | '\'' | '<' | '=' | '`')) => {
                        self.error("unexpected-character-in-unquoted-attribute-value");
                        self.attr_value.push(c);
                    }
                    None => {
                        self.error("eof-in-tag");
                        return self.emit_eof();
                    }
                    Some(c) => self.attr_value.push(c),
                }
            }
            State::AfterAttributeValueQuoted => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ') => self.state = State::BeforeAttributeName,
                Some('/') => self.state = State::SelfClosingStartTag,
                Some('>') => {
                    self.state = State::Data;
                    return self.emit_tag();
                }
                None => {
                    self.error("eof-in-tag");
                    return self.emit_eof();
                }
                Some(_) => {
                    self.error("missing-whitespace-between-attributes");
                    self.reconsume_in(State::BeforeAttributeName);
                }
            },
            State::SelfClosingStartTag => match get!() {
                Some('>') => {
                    self.self_closing = true;
                    self.state = State::Data;
                    return self.emit_tag();
                }
                None => {
                    self.error("eof-in-tag");
                    return self.emit_eof();
                }
                Some(_) => {
                    self.error("unexpected-solidus-in-tag");
                    self.reconsume_in(State::BeforeAttributeName);
                }
            },
            State::BogusComment => match get!() {
                Some('>') => {
                    self.state = State::Data;
                    return self.emit_comment();
                }
                None => {
                    let _ = self.emit_comment();
                    return self.emit_eof();
                }
                Some('\0') => {
                    self.error("unexpected-null-character");
                    self.comment.push('\u{FFFD}');
                }
                Some(c) => self.comment.push(c),
            },
            State::MarkupDeclarationOpen => {
                let from = self.pos;
                match self.lookahead(from, "--", false) {
                    None => return Step::Suspend,
                    Some(true) => {
                        self.consume_ascii(2);
                        self.comment.clear();
                        self.state = State::CommentStart;
                        return Step::Continue;
                    }
                    Some(false) => {}
                }
                match self.lookahead(from, "DOCTYPE", true) {
                    None => return Step::Suspend,
                    Some(true) => {
                        self.consume_ascii(7);
                        self.state = State::Doctype;
                        return Step::Continue;
                    }
                    Some(false) => {}
                }
                match self.lookahead(from, "[CDATA[", false) {
                    None => return Step::Suspend,
                    Some(true) => {
                        self.consume_ascii(7);
                        if self.sink.adjusted_current_node_in_foreign_content() {
                            self.state = State::CdataSection;
                        } else {
                            self.error("cdata-in-html-content");
                            self.comment.clear();
                            self.comment.push_str("[CDATA[");
                            self.state = State::BogusComment;
                        }
                        return Step::Continue;
                    }
                    Some(false) => {}
                }
                if self.exact_errors
                    && let Some(ch) = self.input[self.pos..].chars().next()
                {
                    // The reference order reports the next character's input-stream error
                    // first.
                    let saved = (self.cur_start, self.pos);
                    self.cur_start = self.pos;
                    self.check_input_char(ch);
                    self.cur_start = saved.0;
                    self.checked_until = saved.1 + ch.len_utf8();
                }
                self.error_at_next("incorrectly-opened-comment");
                self.comment.clear();
                self.state = State::BogusComment;
            }
            State::CommentStart => match get!() {
                Some('-') => self.state = State::CommentStartDash,
                Some('>') => {
                    self.error("abrupt-closing-of-empty-comment");
                    self.state = State::Data;
                    return self.emit_comment();
                }
                _ => self.reconsume_in(State::Comment),
            },
            State::CommentStartDash => match get!() {
                Some('-') => self.state = State::CommentEnd,
                Some('>') => {
                    self.error("abrupt-closing-of-empty-comment");
                    self.state = State::Data;
                    return self.emit_comment();
                }
                None => {
                    self.error("eof-in-comment");
                    let _ = self.emit_comment();
                    return self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    self.reconsume_in(State::Comment);
                }
            },
            State::Comment => {
                let (start, end) = self.scan_run(STOP_COMMENT);
                if end > start {
                    let (comment, input) = (&mut self.comment, &self.input);
                    comment.push_str(&input[start..end]);
                }
                match get!() {
                    Some('<') => {
                        self.comment.push('<');
                        self.state = State::CommentLessThanSign;
                    }
                    Some('-') => self.state = State::CommentEndDash,
                    Some('\0') => {
                        self.error("unexpected-null-character");
                        self.comment.push('\u{FFFD}');
                    }
                    None => {
                        self.error("eof-in-comment");
                        let _ = self.emit_comment();
                        return self.emit_eof();
                    }
                    Some(c) => self.comment.push(c),
                }
            }
            State::CommentLessThanSign => match get!() {
                Some('!') => {
                    self.comment.push('!');
                    self.state = State::CommentLessThanSignBang;
                }
                Some('<') => self.comment.push('<'),
                _ => self.reconsume_in(State::Comment),
            },
            State::CommentLessThanSignBang => match get!() {
                Some('-') => self.state = State::CommentLessThanSignBangDash,
                _ => self.reconsume_in(State::Comment),
            },
            State::CommentLessThanSignBangDash => match get!() {
                Some('-') => self.state = State::CommentLessThanSignBangDashDash,
                _ => self.reconsume_in(State::CommentEndDash),
            },
            State::CommentLessThanSignBangDashDash => match get!() {
                Some('>') | None => self.reconsume_in(State::CommentEnd),
                Some(_) => {
                    self.error("nested-comment");
                    self.reconsume_in(State::CommentEnd);
                }
            },
            State::CommentEndDash => match get!() {
                Some('-') => self.state = State::CommentEnd,
                None => {
                    self.error("eof-in-comment");
                    let _ = self.emit_comment();
                    return self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    self.reconsume_in(State::Comment);
                }
            },
            State::CommentEnd => match get!() {
                Some('>') => {
                    self.state = State::Data;
                    return self.emit_comment();
                }
                Some('!') => self.state = State::CommentEndBang,
                Some('-') => self.comment.push('-'),
                None => {
                    self.error("eof-in-comment");
                    let _ = self.emit_comment();
                    return self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--");
                    self.reconsume_in(State::Comment);
                }
            },
            State::CommentEndBang => match get!() {
                Some('-') => {
                    self.comment.push_str("--!");
                    self.state = State::CommentEndDash;
                }
                Some('>') => {
                    self.error("incorrectly-closed-comment");
                    self.state = State::Data;
                    return self.emit_comment();
                }
                None => {
                    self.error("eof-in-comment");
                    let _ = self.emit_comment();
                    return self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--!");
                    self.reconsume_in(State::Comment);
                }
            },
            State::Doctype => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ') => self.state = State::BeforeDoctypeName,
                Some('>') => self.reconsume_in(State::BeforeDoctypeName),
                None => {
                    self.error("eof-in-doctype");
                    self.doctype = Doctype {
                        force_quirks: true,
                        ..Doctype::default()
                    };
                    let _ = self.emit_doctype();
                    return self.emit_eof();
                }
                Some(_) => {
                    self.error("missing-whitespace-before-doctype-name");
                    self.reconsume_in(State::BeforeDoctypeName);
                }
            },
            State::BeforeDoctypeName => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ') => {}
                Some('\0') => {
                    self.error("unexpected-null-character");
                    self.doctype = Doctype {
                        name: Some(String::from('\u{FFFD}')),
                        ..Doctype::default()
                    };
                    self.state = State::DoctypeName;
                }
                Some('>') => {
                    self.error("missing-doctype-name");
                    self.doctype = Doctype {
                        force_quirks: true,
                        ..Doctype::default()
                    };
                    self.state = State::Data;
                    return self.emit_doctype();
                }
                None => {
                    self.error("eof-in-doctype");
                    self.doctype = Doctype {
                        force_quirks: true,
                        ..Doctype::default()
                    };
                    let _ = self.emit_doctype();
                    return self.emit_eof();
                }
                Some(c) => {
                    self.doctype = Doctype {
                        name: Some(String::from(c.to_ascii_lowercase())),
                        ..Doctype::default()
                    };
                    self.state = State::DoctypeName;
                }
            },
            State::DoctypeName => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ') => self.state = State::AfterDoctypeName,
                Some('>') => {
                    self.state = State::Data;
                    return self.emit_doctype();
                }
                Some('\0') => {
                    self.error("unexpected-null-character");
                    doctype_push(&mut self.doctype.name, '\u{FFFD}');
                }
                None => {
                    self.error("eof-in-doctype");
                    self.doctype.force_quirks = true;
                    let _ = self.emit_doctype();
                    return self.emit_eof();
                }
                Some(c) => doctype_push(&mut self.doctype.name, c.to_ascii_lowercase()),
            },
            State::AfterDoctypeName => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ') => {}
                Some('>') => {
                    self.state = State::Data;
                    return self.emit_doctype();
                }
                None => {
                    self.error("eof-in-doctype");
                    self.doctype.force_quirks = true;
                    let _ = self.emit_doctype();
                    return self.emit_eof();
                }
                Some(_) => {
                    let from = self.cur_start;
                    let public = self.lookahead(from, "PUBLIC", true);
                    let system = self.lookahead(from, "SYSTEM", true);
                    match (public, system) {
                        (Some(true), _) => {
                            self.pos = from;
                            self.consume_ascii(6);
                            self.state = State::AfterDoctypePublicKeyword;
                        }
                        (_, Some(true)) => {
                            self.pos = from;
                            self.consume_ascii(6);
                            self.state = State::AfterDoctypeSystemKeyword;
                        }
                        (None, _) | (_, None) => {
                            // Wait for enough input to decide; reconsume this character then.
                            self.reconsume = true;
                            return Step::Suspend;
                        }
                        (Some(false), Some(false)) => {
                            self.error("invalid-character-sequence-after-doctype-name");
                            self.doctype.force_quirks = true;
                            self.reconsume_in(State::BogusDoctype);
                        }
                    }
                }
            },
            State::AfterDoctypePublicKeyword | State::AfterDoctypeSystemKeyword => {
                let public = self.state == State::AfterDoctypePublicKeyword;
                match get!() {
                    Some('\t' | '\n' | '\x0C' | ' ') => {
                        self.state = if public {
                            State::BeforeDoctypePublicIdentifier
                        } else {
                            State::BeforeDoctypeSystemIdentifier
                        };
                    }
                    Some(quote @ ('"' | '\'')) => {
                        self.error(if public {
                            "missing-whitespace-after-doctype-public-keyword"
                        } else {
                            "missing-whitespace-after-doctype-system-keyword"
                        });
                        self.begin_doctype_identifier(public, quote);
                    }
                    Some('>') => {
                        self.error(if public {
                            "missing-doctype-public-identifier"
                        } else {
                            "missing-doctype-system-identifier"
                        });
                        self.doctype.force_quirks = true;
                        self.state = State::Data;
                        return self.emit_doctype();
                    }
                    None => {
                        self.error("eof-in-doctype");
                        self.doctype.force_quirks = true;
                        let _ = self.emit_doctype();
                        return self.emit_eof();
                    }
                    Some(_) => {
                        self.error(if public {
                            "missing-quote-before-doctype-public-identifier"
                        } else {
                            "missing-quote-before-doctype-system-identifier"
                        });
                        self.doctype.force_quirks = true;
                        self.reconsume_in(State::BogusDoctype);
                    }
                }
            }
            State::BeforeDoctypePublicIdentifier | State::BeforeDoctypeSystemIdentifier => {
                let public = self.state == State::BeforeDoctypePublicIdentifier;
                match get!() {
                    Some('\t' | '\n' | '\x0C' | ' ') => {}
                    Some(quote @ ('"' | '\'')) => self.begin_doctype_identifier(public, quote),
                    Some('>') => {
                        self.error(if public {
                            "missing-doctype-public-identifier"
                        } else {
                            "missing-doctype-system-identifier"
                        });
                        self.doctype.force_quirks = true;
                        self.state = State::Data;
                        return self.emit_doctype();
                    }
                    None => {
                        self.error("eof-in-doctype");
                        self.doctype.force_quirks = true;
                        let _ = self.emit_doctype();
                        return self.emit_eof();
                    }
                    Some(_) => {
                        self.error(if public {
                            "missing-quote-before-doctype-public-identifier"
                        } else {
                            "missing-quote-before-doctype-system-identifier"
                        });
                        self.doctype.force_quirks = true;
                        self.reconsume_in(State::BogusDoctype);
                    }
                }
            }
            State::DoctypePublicIdentifierDoubleQuoted
            | State::DoctypePublicIdentifierSingleQuoted
            | State::DoctypeSystemIdentifierDoubleQuoted
            | State::DoctypeSystemIdentifierSingleQuoted => {
                let (public, quote) = match self.state {
                    State::DoctypePublicIdentifierDoubleQuoted => (true, '"'),
                    State::DoctypePublicIdentifierSingleQuoted => (true, '\''),
                    State::DoctypeSystemIdentifierDoubleQuoted => (false, '"'),
                    _ => (false, '\''),
                };
                let c = get!();
                let id = if public {
                    &mut self.doctype.public_id
                } else {
                    &mut self.doctype.system_id
                };
                match c {
                    Some(c) if c == quote => {
                        self.state = if public {
                            State::AfterDoctypePublicIdentifier
                        } else {
                            State::AfterDoctypeSystemIdentifier
                        };
                    }
                    Some('\0') => {
                        doctype_push(id, '\u{FFFD}');
                        self.error("unexpected-null-character");
                    }
                    Some('>') => {
                        self.error(if public {
                            "abrupt-doctype-public-identifier"
                        } else {
                            "abrupt-doctype-system-identifier"
                        });
                        self.doctype.force_quirks = true;
                        self.state = State::Data;
                        return self.emit_doctype();
                    }
                    None => {
                        self.error("eof-in-doctype");
                        self.doctype.force_quirks = true;
                        let _ = self.emit_doctype();
                        return self.emit_eof();
                    }
                    Some(c) => doctype_push(id, c),
                }
            }
            State::AfterDoctypePublicIdentifier
            | State::BetweenDoctypePublicAndSystemIdentifiers => {
                let after = self.state == State::AfterDoctypePublicIdentifier;
                match get!() {
                    Some('\t' | '\n' | '\x0C' | ' ') => {
                        if after {
                            self.state = State::BetweenDoctypePublicAndSystemIdentifiers;
                        }
                    }
                    Some('>') => {
                        self.state = State::Data;
                        return self.emit_doctype();
                    }
                    Some(quote @ ('"' | '\'')) => {
                        if after {
                            self.error(
                                "missing-whitespace-between-doctype-public-and-system-identifiers",
                            );
                        }
                        self.begin_doctype_identifier(false, quote);
                    }
                    None => {
                        self.error("eof-in-doctype");
                        self.doctype.force_quirks = true;
                        let _ = self.emit_doctype();
                        return self.emit_eof();
                    }
                    Some(_) => {
                        self.error("missing-quote-before-doctype-system-identifier");
                        self.doctype.force_quirks = true;
                        self.reconsume_in(State::BogusDoctype);
                    }
                }
            }
            State::AfterDoctypeSystemIdentifier => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ') => {}
                Some('>') => {
                    self.state = State::Data;
                    return self.emit_doctype();
                }
                None => {
                    self.error("eof-in-doctype");
                    self.doctype.force_quirks = true;
                    let _ = self.emit_doctype();
                    return self.emit_eof();
                }
                Some(_) => {
                    self.error("unexpected-character-after-doctype-system-identifier");
                    self.reconsume_in(State::BogusDoctype);
                }
            },
            State::BogusDoctype => match get!() {
                Some('>') => {
                    self.state = State::Data;
                    return self.emit_doctype();
                }
                Some('\0') => self.error("unexpected-null-character"),
                None => {
                    let _ = self.emit_doctype();
                    return self.emit_eof();
                }
                Some(_) => {}
            },
            State::CdataSection => match get!() {
                Some(']') => self.state = State::CdataSectionBracket,
                Some('\0') => return self.emit_null(),
                None => {
                    self.error("eof-in-cdata");
                    return self.emit_eof();
                }
                Some(c) => self.emit_char(c),
            },
            State::CdataSectionBracket => match get!() {
                Some(']') => self.state = State::CdataSectionEnd,
                _ => {
                    self.emit_char(']');
                    self.reconsume_in(State::CdataSection);
                }
            },
            State::CdataSectionEnd => match get!() {
                Some(']') => self.emit_char(']'),
                Some('>') => self.state = State::Data,
                _ => {
                    self.emit_str("]]");
                    self.reconsume_in(State::CdataSection);
                }
            },
            State::ProcessingInstructionOpen => match get!() {
                Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                    self.reconsume_in(State::ProcessingInstructionTarget);
                }
                None => {
                    self.error("eof-in-processing-instruction");
                    return self.emit_eof();
                }
                Some(_) => {
                    self.error("invalid-first-character-of-processing-instruction-target");
                    self.temp_to_comment();
                    self.reconsume_in(State::BogusComment);
                }
            },
            State::ProcessingInstructionTarget => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ' | '?' | '>') => {
                    if self.temp.eq_ignore_ascii_case("xml")
                        || self.temp.eq_ignore_ascii_case("xml-stylesheet")
                    {
                        self.error("disallowed-processing-instruction-target");
                        self.temp_to_comment();
                        self.reconsume_in(State::BogusComment);
                    } else {
                        self.pi_target.clear();
                        self.pi_target.push_str(&self.temp);
                        self.pi_data.clear();
                        self.pi_start = self.cur_start;
                        self.reconsume_in(State::AfterProcessingInstructionTarget);
                    }
                }
                Some(c) if c.is_ascii_alphanumeric() || c == '-' || c == '_' => self.temp.push(c),
                None => {
                    self.error("eof-in-processing-instruction");
                    return self.emit_eof();
                }
                Some(_) => {
                    self.error("invalid-processing-instruction-target");
                    self.temp_to_comment();
                    self.reconsume_in(State::BogusComment);
                }
            },
            State::AfterProcessingInstructionTarget => match get!() {
                Some('\t' | '\n' | '\x0C' | ' ') => {}
                _ => self.reconsume_in(State::ProcessingInstructionData),
            },
            State::ProcessingInstructionData => match get!() {
                Some('?') => self.state = State::ProcessingInstructionQuestionable,
                Some('>') => {
                    self.state = State::Data;
                    return self.emit_pi();
                }
                None => {
                    self.cur_start = self.pi_start;
                    self.error("eof-in-processing-instruction");
                    return self.emit_eof();
                }
                Some(c) => self.pi_data.push(c),
            },
            State::ProcessingInstructionQuestionable => match get!() {
                Some('>') => {
                    self.state = State::Data;
                    return self.emit_pi();
                }
                None => {
                    self.cur_start = self.pi_start;
                    self.error("eof-in-processing-instruction");
                    return self.emit_eof();
                }
                Some(_) => {
                    self.pi_data.push('?');
                    self.reconsume_in(State::ProcessingInstructionData);
                }
            },
            State::CharacterReference => {
                self.temp.clear();
                self.temp.push('&');
                match get!() {
                    Some(c) if c.is_ascii_alphanumeric() => {
                        self.reconsume_in(State::NamedCharacterReference);
                    }
                    Some('#') => {
                        self.temp.push('#');
                        self.state = State::NumericCharacterReference;
                    }
                    _ => {
                        self.flush_char_ref();
                        let state = self.return_state;
                        self.reconsume_in(state);
                    }
                }
            }
            State::NamedCharacterReference => return self.named_character_reference(),
            State::AmbiguousAmpersand => match get!() {
                Some(c) if c.is_ascii_alphanumeric() => {
                    if self.char_ref_in_attribute() {
                        self.attr_value.push(c);
                    } else {
                        self.emit_char(c);
                    }
                }
                Some(';') => {
                    self.error("unknown-named-character-reference");
                    let state = self.return_state;
                    self.reconsume_in(state);
                }
                _ => {
                    let state = self.return_state;
                    self.reconsume_in(state);
                }
            },
            State::NumericCharacterReference => {
                self.char_ref_code = 0;
                match get!() {
                    Some(c @ ('x' | 'X')) => {
                        self.temp.push(c);
                        self.state = State::HexadecimalCharacterReferenceStart;
                    }
                    Some(c) if c.is_ascii_digit() => {
                        self.reconsume_in(State::DecimalCharacterReference);
                    }
                    _ => {
                        self.error("absence-of-digits-in-numeric-character-reference");
                        self.flush_char_ref();
                        let state = self.return_state;
                        self.reconsume_in(state);
                    }
                }
            }
            State::HexadecimalCharacterReferenceStart => match get!() {
                Some(c) if c.is_ascii_hexdigit() => {
                    self.reconsume_in(State::HexadecimalCharacterReference);
                }
                _ => {
                    self.error("absence-of-digits-in-numeric-character-reference");
                    self.flush_char_ref();
                    let state = self.return_state;
                    self.reconsume_in(state);
                }
            },
            State::HexadecimalCharacterReference | State::DecimalCharacterReference => {
                let radix = if self.state == State::HexadecimalCharacterReference {
                    16
                } else {
                    10
                };
                match get!() {
                    Some(c) if c.is_digit(radix) => {
                        let digit = c.to_digit(radix).unwrap_or(0);
                        self.char_ref_code = self
                            .char_ref_code
                            .saturating_mul(radix)
                            .saturating_add(digit)
                            .min(0x11_0000);
                    }
                    Some(';') => self.state = State::NumericCharacterReferenceEnd,
                    _ => {
                        self.error("missing-semicolon-after-character-reference");
                        self.reconsume_in(State::NumericCharacterReferenceEnd);
                    }
                }
            }
            State::NumericCharacterReferenceEnd => {
                let ch = self.numeric_reference_char();
                self.temp.clear();
                self.temp.push(ch);
                self.flush_char_ref();
                self.state = self.return_state;
            }
        }
        Step::Continue
    }

    /// Consume `n` ASCII characters starting at the next input character.
    fn consume_ascii(&mut self, n: usize) {
        self.cur_start = self.pos + n - 1;
        self.pos += n;
        self.cur_char = self.input[self.cur_start..].chars().next();
    }

    fn begin_doctype_identifier(&mut self, public: bool, quote: char) {
        let double = quote == '"';
        if public {
            self.doctype.public_id = Some(String::new());
            self.state = if double {
                State::DoctypePublicIdentifierDoubleQuoted
            } else {
                State::DoctypePublicIdentifierSingleQuoted
            };
        } else {
            self.doctype.system_id = Some(String::new());
            self.state = if double {
                State::DoctypeSystemIdentifierDoubleQuoted
            } else {
                State::DoctypeSystemIdentifierSingleQuoted
            };
        }
    }

    /// *Convert the temporary buffer to a comment*.
    fn temp_to_comment(&mut self) {
        self.comment.clear();
        self.comment.push('?');
        self.comment.push_str(&self.temp);
    }

    fn named_character_reference(&mut self) -> Step {
        // Entered by reconsuming the first alphanumeric character.
        let start = if self.reconsume {
            self.cur_start
        } else {
            self.pos
        };
        let input = &self.input.as_bytes()[start..];
        let found = match char_ref::match_named(input, self.eof) {
            char_ref::Match::NeedMore => return Step::Suspend,
            char_ref::Match::Found(found) => Some(found),
            char_ref::Match::None => None,
        };
        let Some(found) = found else {
            self.reconsume = false;
            self.pos = start;
            self.flush_char_ref();
            self.state = State::AmbiguousAmpersand;
            return Step::Continue;
        };
        let name_len = found.len;
        self.reconsume = false;
        self.pos = start + name_len;
        self.cur_start = self.pos - 1;
        self.cur_char = Some(char::from(self.input.as_bytes()[self.cur_start]));
        let last_is_semicolon = self.input.as_bytes()[self.cur_start] == b';';
        let next = self.input.as_bytes().get(self.pos).copied();
        if self.char_ref_in_attribute()
            && !last_is_semicolon
            && next.is_some_and(|b| b == b'=' || b.is_ascii_alphanumeric())
        {
            let (temp, input) = (&mut self.temp, &self.input);
            temp.push_str(&input[start..start + name_len]);
            self.flush_char_ref();
            self.state = self.return_state;
            return Step::Continue;
        }
        if !last_is_semicolon {
            self.error_at_next("missing-semicolon-after-character-reference");
        }
        self.temp.clear();
        self.temp.push(found.first);
        if let Some(second) = found.second {
            self.temp.push(second);
        }
        self.flush_char_ref();
        self.state = self.return_state;
        Step::Continue
    }

    fn numeric_reference_char(&mut self) -> char {
        let mut code = self.char_ref_code;
        // Errors here are located at the character after the reference.
        let at = if self.reconsume {
            self.cur_start
        } else {
            self.pos
        };
        let saved = self.cur_start;
        self.cur_start = at;
        if code == 0 {
            self.error("null-character-reference");
            code = 0xFFFD;
        } else if code > 0x10_FFFF {
            self.error("character-reference-outside-unicode-range");
            code = 0xFFFD;
        } else if (0xD800..=0xDFFF).contains(&code) {
            self.error("surrogate-character-reference");
            code = 0xFFFD;
        } else if is_noncharacter(code) {
            self.error("noncharacter-character-reference");
        } else if code == 0x0D
            || ((code < 0x20 || (0x7F..=0x9F).contains(&code))
                && !matches!(code, 0x09 | 0x0A | 0x0C | 0x20))
        {
            self.error("control-character-reference");
            if let Some(mapped) = errors::c1_replacement(code) {
                code = mapped;
            }
        }
        self.cur_start = saved;
        char::from_u32(code).unwrap_or('\u{FFFD}')
    }
}

fn doctype_push(field: &mut Option<String>, ch: char) {
    field.get_or_insert_with(String::new).push(ch);
}

/// Whether `code` is a Unicode noncharacter.
const fn is_noncharacter(code: u32) -> bool {
    (code >= 0xFDD0 && code <= 0xFDEF) || (code & 0xFFFE == 0xFFFE && code <= 0x10_FFFF)
}

/// Append `chunk` to `out` with CR LF and lone CR replaced by LF.
fn append_normalized(out: &mut String, chunk: &str, last_was_cr: &mut bool) {
    let mut rest = chunk;
    if *last_was_cr && rest.starts_with('\n') {
        rest = &rest[1..];
    }
    *last_was_cr = false;
    while let Some(index) = rest.find('\r') {
        out.push_str(&rest[..index]);
        out.push('\n');
        rest = &rest[index + 1..];
        if rest.starts_with('\n') {
            rest = &rest[1..];
        } else if rest.is_empty() {
            *last_was_cr = true;
        }
    }
    out.push_str(rest);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Collect(Vec<String>);

    impl TokenSink for Collect {
        fn process_token(&mut self, token: Token<'_>, _: Position) -> SinkResult {
            self.0.push(format!("{token:?}"));
            SinkResult::Continue
        }
    }

    #[test]
    fn newline_normalization_across_chunks() {
        let mut out = String::new();
        let mut cr = false;
        append_normalized(&mut out, "a\r", &mut cr);
        append_normalized(&mut out, "\nb\r\r\nc\r", &mut cr);
        append_normalized(&mut out, "d", &mut cr);
        assert_eq!(out, "a\nb\n\nc\nd");
    }

    #[test]
    fn streaming_one_byte_at_a_time_matches_whole_input() {
        let input =
            "<!DOCTYPE html><p class=x title='a&amp;b'>Hi &notin; &copy there<!-- c --></p>";
        let mut whole = Tokenizer::new(Collect::default(), TokenizerOpts::default());
        whole.feed(input);
        whole.end();
        assert_eq!(whole.run(), RunResult::Done);
        let mut pieces = Tokenizer::new(Collect::default(), TokenizerOpts::default());
        for ch in input.chars() {
            pieces.feed(ch.encode_utf8(&mut [0; 4]));
            assert_eq!(pieces.run(), RunResult::NeedInput);
        }
        pieces.end();
        assert_eq!(pieces.run(), RunResult::Done);
        let join = |tokens: &[String]| tokens.join("").replace("\")Characters(\"", "");
        assert_eq!(join(&whole.sink.0), join(&pieces.sink.0));
    }
}
