//! The streaming parser: bytes in, tree out.
//!
//! [`Parser`] sniffs the encoding, decodes incrementally, tokenizes and builds the tree as
//! input arrives. It pauses after each `</script>` when scripting is enabled so a script
//! engine can run the script (and call [`Parser::document_write`]) before
//! [`Parser::resume`].

use crate::encoding::{Confidence, Decoder, Encoding, sniff, sniff_bom};
use crate::sink::TreeSink;
use crate::tokenizer::{RunResult, Tokenizer, TokenizerOpts};
use crate::tree_builder::{TreeBuilder, TreeBuilderOpts};
use crate::types::{Attribute, QualName};

/// Bytes decoded and tokenized per step, so a `<meta charset>` can switch decoders before
/// much more is decoded.
const DECODE_SLICE: usize = 8 * 1024;

/// Parser options.
#[derive(Debug, Clone)]
pub struct ParseOpts {
    /// Tokenizer options.
    pub tokenizer: TokenizerOpts,
    /// Tree builder options.
    pub tree_builder: TreeBuilderOpts,
    /// The encoding the transport layer declared (a `Content-Type` charset).
    pub transport_encoding: Option<Encoding>,
    /// The encoding to assume when nothing declares one.
    pub default_encoding: Encoding,
    /// How many bytes the `<meta>` prescan may look at.
    pub prescan_bytes: usize,
}

impl Default for ParseOpts {
    fn default() -> Self {
        Self {
            tokenizer: TokenizerOpts::default(),
            tree_builder: TreeBuilderOpts::default(),
            transport_encoding: None,
            default_encoding: Encoding::Windows1252,
            prescan_bytes: 1024,
        }
    }
}

/// The encoding sniffing inputs from [`ParseOpts`].
#[derive(Debug, Clone, Copy)]
struct Sniffing {
    transport: Option<Encoding>,
    default: Encoding,
    prescan_bytes: usize,
}

/// Where parsing stands after feeding input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseStatus<H> {
    /// All input so far is parsed; feed more or call [`Parser::finish`].
    NeedInput,
    /// A script ended. Run it (optionally calling [`Parser::document_write`]), then call
    /// [`Parser::resume`].
    Script(H),
    /// The document is complete.
    Done,
}

/// A streaming HTML parser building into a [`TreeSink`].
pub struct Parser<S: TreeSink> {
    tokenizer: Tokenizer<TreeBuilder<S>>,
    decoder: Option<Decoder>,
    encoding: Encoding,
    confidence: Confidence,
    reparse: Option<Encoding>,
    bytes: Vec<u8>,
    bytes_start: usize,
    finished: bool,
    transport: Option<Encoding>,
    default_encoding: Encoding,
    prescan_bytes: usize,
    decoded: String,
}

impl<S: TreeSink> Parser<S> {
    /// A parser for a whole document.
    #[must_use]
    pub fn new(sink: S, opts: ParseOpts) -> Self {
        let ParseOpts {
            tokenizer,
            tree_builder,
            transport_encoding,
            default_encoding,
            prescan_bytes,
        } = opts;
        let builder = TreeBuilder::new(sink, tree_builder);
        let sniffing = Sniffing {
            transport: transport_encoding,
            default: default_encoding,
            prescan_bytes,
        };
        Self::with_builder(builder, tokenizer, sniffing)
    }

    /// A parser for the HTML fragment parsing algorithm (`innerHTML`), with `context` as the
    /// context element. The fragment's nodes become the children of
    /// [`Parser::fragment_root`]. Feed it with [`Parser::feed_str`].
    #[must_use]
    pub fn new_fragment(
        sink: S,
        context: &QualName,
        context_attrs: &[Attribute],
        form: Option<S::Handle>,
        opts: ParseOpts,
    ) -> Self {
        let ParseOpts {
            mut tokenizer,
            tree_builder,
            transport_encoding,
            default_encoding,
            prescan_bytes,
        } = opts;
        let (builder, state) =
            TreeBuilder::new_for_fragment(sink, context, context_attrs, form, tree_builder);
        tokenizer.initial_state = state;
        let sniffing = Sniffing {
            transport: transport_encoding,
            default: default_encoding,
            prescan_bytes,
        };
        Self::with_builder(builder, tokenizer, sniffing)
    }

    fn with_builder(builder: TreeBuilder<S>, tokenizer: TokenizerOpts, sniffing: Sniffing) -> Self {
        let Sniffing {
            transport: transport_encoding,
            default: default_encoding,
            prescan_bytes,
        } = sniffing;
        Self {
            tokenizer: Tokenizer::new(builder, tokenizer),
            decoder: None,
            encoding: default_encoding,
            confidence: Confidence::Tentative,
            reparse: None,
            bytes: Vec::new(),
            bytes_start: 0,
            finished: false,
            transport: transport_encoding,
            default_encoding,
            prescan_bytes,
            decoded: String::new(),
        }
    }

    /// The `html` element holding a fragment parse's result.
    #[must_use]
    pub fn fragment_root(&self) -> Option<S::Handle> {
        self.tokenizer.sink.fragment_root()
    }

    /// The sink.
    #[must_use]
    pub const fn sink(&self) -> &S {
        &self.tokenizer.sink.sink
    }

    /// The sink, mutably (a script engine mutates the tree while the parser is paused).
    pub const fn sink_mut(&mut self) -> &mut S {
        &mut self.tokenizer.sink.sink
    }

    /// The tree builder.
    #[must_use]
    pub const fn tree_builder(&self) -> &TreeBuilder<S> {
        &self.tokenizer.sink
    }

    /// Finish and return the sink.
    #[must_use]
    pub fn into_sink(self) -> S {
        self.tokenizer.sink.sink
    }

    /// The encoding being decoded.
    #[must_use]
    pub const fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// The confidence in [`Parser::encoding`].
    #[must_use]
    pub const fn confidence(&self) -> Confidence {
        self.confidence
    }

    /// A `<meta>` declared an encoding that differs from the one used after non-ASCII bytes
    /// were already decoded; the document should be parsed again with this encoding (HTML
    /// §13.2.3.4).
    #[must_use]
    pub const fn reparse_required(&self) -> Option<Encoding> {
        self.reparse
    }

    /// Feed bytes of the document.
    pub fn feed(&mut self, bytes: &[u8]) -> ParseStatus<S::Handle> {
        self.bytes.extend_from_slice(bytes);
        self.pump()
    }

    /// Feed already-decoded characters (the confidence becomes irrelevant).
    pub fn feed_str(&mut self, text: &str) -> ParseStatus<S::Handle> {
        if self.decoder.is_none() {
            self.decoder = Some(Decoder::new(Encoding::Utf8));
            self.encoding = Encoding::Utf8;
            self.confidence = Confidence::Irrelevant;
        }
        self.tokenizer.feed(text);
        self.pump()
    }

    /// Signal the end of the input and finish parsing (unless a script pauses it first).
    pub fn finish(&mut self) -> ParseStatus<S::Handle> {
        self.finished = true;
        self.pump()
    }

    /// Continue after a [`ParseStatus::Script`] pause.
    pub fn resume(&mut self) -> ParseStatus<S::Handle> {
        self.pump()
    }

    /// Insert characters at the insertion point (`document.write()` while a script runs).
    pub fn document_write(&mut self, text: &str) {
        self.tokenizer.insert(text);
    }

    /// The line of the document, counted from 1, that a script which the parser waits for ends
    /// on. `None` for one in text from [`Parser::document_write`]. It costs a look at the text
    /// since the last call.
    pub fn line(&mut self) -> Option<u32> {
        self.tokenizer.line()
    }

    fn sniff(&mut self) -> bool {
        let available = &self.bytes[self.bytes_start..];
        let enough = self.finished
            || available.len() >= self.prescan_bytes
            || self.transport.is_some()
            || (available.len() >= 3 && sniff_bom(available).is_some());
        if !enough {
            // Wait for a BOM or enough bytes to prescan.
            return false;
        }
        let (encoding, confidence) = sniff(
            available,
            self.transport,
            self.default_encoding,
            self.prescan_bytes,
        );
        if let Some((_, bom_len)) = sniff_bom(available) {
            self.bytes_start += bom_len;
        }
        self.encoding = encoding;
        self.confidence = confidence;
        self.decoder = Some(Decoder::new(encoding));
        true
    }

    fn pump(&mut self) -> ParseStatus<S::Handle> {
        loop {
            match self.tokenizer.run() {
                RunResult::Script => {
                    let script = self.tokenizer.sink.take_pending_script();
                    if let Some(script) = script {
                        return ParseStatus::Script(script);
                    }
                    continue;
                }
                RunResult::Done => return ParseStatus::Done,
                RunResult::NeedInput => {}
            }
            self.apply_declared_encoding();
            if self.decoder.is_none() && !self.sniff() {
                return ParseStatus::NeedInput;
            }
            let Some(decoder) = self.decoder.as_mut() else {
                return ParseStatus::NeedInput;
            };
            let available = self.bytes.len() - self.bytes_start;
            if available > 0 {
                let mut take = available.min(DECODE_SLICE);
                if self.confidence == Confidence::Tentative
                    && decoder.ascii_only()
                    && self.encoding.is_ascii_compatible()
                {
                    // Tokenize the ASCII prefix before decoding any other byte, so a `<meta>`
                    // in it can still switch decoders without a reparse.
                    let window = &self.bytes[self.bytes_start..self.bytes_start + take];
                    if let Some(ascii) = window.iter().position(|b| !b.is_ascii())
                        && ascii > 0
                    {
                        take = ascii;
                    }
                }
                let slice = &self.bytes[self.bytes_start..self.bytes_start + take];
                self.decoded.clear();
                let last = self.finished && take == available;
                decoder.decode(slice, &mut self.decoded, last);
                self.bytes_start += take;
                if self.bytes_start == self.bytes.len() {
                    self.bytes.clear();
                    self.bytes_start = 0;
                } else if self.bytes_start > 64 * 1024 {
                    self.bytes.drain(..self.bytes_start);
                    self.bytes_start = 0;
                }
                self.tokenizer.feed(&self.decoded);
                if last {
                    self.tokenizer.end();
                }
                continue;
            }
            if self.finished && !self.tokenizer.is_done() {
                self.decoded.clear();
                decoder.decode(&[], &mut self.decoded, true);
                self.tokenizer.feed(&self.decoded);
                self.tokenizer.end();
                continue;
            }
            return ParseStatus::NeedInput;
        }
    }

    /// *Change the encoding* when a `<meta>` declared one (HTML §13.2.3.4).
    fn apply_declared_encoding(&mut self) {
        let Some(declared) = self.tokenizer.sink.take_declared_encoding() else {
            return;
        };
        if self.confidence != Confidence::Tentative {
            return;
        }
        if self.encoding.is_utf16() {
            self.confidence = Confidence::Certain;
            return;
        }
        let declared = declared.for_html_declaration();
        if declared == self.encoding {
            self.confidence = Confidence::Certain;
            return;
        }
        let ascii_so_far = self.decoder.as_ref().is_none_or(Decoder::ascii_only);
        if ascii_so_far && self.encoding.is_ascii_compatible() && declared.is_ascii_compatible() {
            self.decoder = Some(Decoder::new(declared));
            self.encoding = declared;
        } else {
            self.reparse = Some(declared);
        }
        self.confidence = Confidence::Certain;
    }
}

/// Parse a whole document from bytes.
#[must_use]
pub fn parse_document<S: TreeSink>(sink: S, bytes: &[u8], opts: ParseOpts) -> S {
    let mut parser = Parser::new(sink, opts);
    let _ = parser.feed(bytes);
    while let ParseStatus::Script(_) = parser.finish() {}
    parser.into_sink()
}

/// Parse a whole document from a string.
#[must_use]
pub fn parse_document_str<S: TreeSink>(sink: S, html: &str, opts: ParseOpts) -> S {
    let mut parser = Parser::new(sink, opts);
    let _ = parser.feed_str(html);
    while let ParseStatus::Script(_) = parser.finish() {}
    parser.into_sink()
}

/// Parse a fragment in the context of `context`. Returns the sink and the `html` element
/// whose children are the fragment.
///
/// # Panics
///
/// Never: a fragment parser always has a root element.
#[must_use]
pub fn parse_fragment<S: TreeSink>(
    sink: S,
    context: &QualName,
    context_attrs: &[Attribute],
    html: &str,
    opts: ParseOpts,
) -> (S, S::Handle) {
    let mut parser = Parser::new_fragment(sink, context, context_attrs, None, opts);
    let _ = parser.feed_str(html);
    while let ParseStatus::Script(_) = parser.finish() {}
    let root = parser
        .fragment_root()
        .expect("a fragment parser always has a root");
    (parser.into_sink(), root)
}
