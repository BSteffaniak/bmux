//! Throughput and allocation checks on a large generated document.
//!
//! The allocation check runs by default. The throughput benchmark is ignored; run it
//! optimized with
//!
//! ```text
//! cargo test --release -p bmux_html_parser --test bench -- --ignored --nocapture
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use bmux_html_parser::{
    Dom, ParseOpts, Position, RunResult, SinkResult, Token, TokenSink, Tokenizer, TokenizerOpts,
    parse_document,
};

struct Counting;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator, only counting calls.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// A document of roughly `bytes` bytes: article markup with text, links, entities, tables,
/// inline SVG, comments and scripts.
fn document(bytes: usize) -> String {
    let block = "<article class=\"post\" data-id=\"42\"><h2><a href=\"/posts/42?x=1&amp;y=2\">\
        A heading with caf\u{e9} &amp; entities &copy; &#x1F600;</a></h2>\n\
        <p>Lorem ipsum dolor sit amet, <em>consectetur</em> adipiscing elit, sed do eiusmod \
        tempor incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam, quis \
        nostrud <b>exercitation <i>ullamco</b> laboris</i> nisi ut aliquip ex ea commodo.</p>\n\
        <ul><li>One<li>Two<li>Three</ul><table><tr><td>1<td>2<tr><td>3<td>4</table>\n\
        <svg viewBox=\"0 0 10 10\"><path d=\"M0 0L10 10\"/></svg><!-- a comment -->\n\
        <script>if (a < b && c) { run(\"</p>\"); }</script></article>\n";
    let mut out = String::with_capacity(bytes + block.len());
    out.push_str("<!DOCTYPE html><html><head><title>Bench</title></head><body>");
    while out.len() < bytes {
        out.push_str(block);
    }
    out
}

/// A sink that counts tokens and keeps nothing.
#[derive(Default)]
struct Discard {
    tokens: usize,
}

impl TokenSink for Discard {
    fn process_token(&mut self, _: Token<'_>, _: Position) -> SinkResult {
        self.tokens += 1;
        SinkResult::Continue
    }
}

fn tokenize(input: &str) -> usize {
    let mut tokenizer = Tokenizer::new(Discard::default(), TokenizerOpts::default());
    for chunk in input.as_bytes().chunks(16 * 1024) {
        tokenizer.feed(std::str::from_utf8(chunk).unwrap_or_default());
        let _ = tokenizer.run();
    }
    tokenizer.end();
    assert_eq!(tokenizer.run(), RunResult::Done);
    tokenizer.sink.tokens
}

#[test]
fn tokenizer_does_not_allocate_per_character() {
    // ASCII-only chunks so the chunked str conversion above never splits a character.
    let input = document(1 << 20).replace(['\u{e9}'], "e");
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    let tokens = tokenize(&input);
    let allocations = ALLOCATIONS.load(Ordering::Relaxed) - before;
    // Tags allocate their name and attributes; characters never allocate.
    assert!(
        allocations < tokens,
        "{allocations} allocations for {tokens} tokens over {} bytes",
        input.len()
    );
    assert!(allocations * 8 < input.len(), "{allocations} allocations");
}

#[test]
#[ignore = "benchmark: run with --release --ignored --nocapture"]
fn throughput() {
    let input = document(32 << 20).replace(['\u{e9}'], "e");
    let megabytes = input.len() as f64 / (1024.0 * 1024.0);
    for _ in 0..2 {
        let start = Instant::now();
        let tokens = tokenize(&input);
        let elapsed = start.elapsed().as_secs_f64();
        println!(
            "tokenizer: {megabytes:.1} MiB, {tokens} tokens in {elapsed:.3}s = {:.0} MiB/s",
            megabytes / elapsed
        );
        let start = Instant::now();
        let dom = parse_document(Dom::new(), input.as_bytes(), ParseOpts::default());
        let elapsed = start.elapsed().as_secs_f64();
        println!(
            "parse to Dom (bytes, sniffing, decoding, tree building): {megabytes:.1} MiB, {} nodes in {elapsed:.3}s = {:.0} MiB/s",
            dom.len(),
            megabytes / elapsed
        );
    }
}

/// A tree sink that records only parent links, to time the tree builder without a DOM.
#[derive(Default)]
struct Links {
    parents: Vec<Option<usize>>,
}

impl bmux_html_parser::TreeSink for Links {
    type Handle = usize;

    fn document(&self) -> usize {
        0
    }

    fn create_element(
        &mut self,
        _: bmux_html_parser::QualName,
        _: Vec<bmux_html_parser::Attribute>,
        _: bmux_html_parser::ElementFlags,
    ) -> usize {
        self.parents.push(None);
        self.parents.len()
    }

    fn create_comment(&mut self, _: &str) -> usize {
        self.parents.push(None);
        self.parents.len()
    }

    fn create_processing_instruction(&mut self, _: &str, _: &str) -> usize {
        self.parents.push(None);
        self.parents.len()
    }

    fn append_doctype(&mut self, _: &str, _: &str, _: &str) {}

    fn insert(&mut self, parent: &usize, _: Option<&usize>, child: &usize) {
        self.parents[*child - 1] = Some(*parent);
    }

    fn insert_text(&mut self, _: &usize, _: Option<&usize>, _: &str) {}

    fn parent(&self, node: &usize) -> Option<usize> {
        node.checked_sub(1).and_then(|i| self.parents[i])
    }

    fn same_node(&self, a: &usize, b: &usize) -> bool {
        a == b
    }

    fn template_contents(&self, template: &usize) -> usize {
        *template
    }

    fn add_attributes_if_missing(&mut self, _: &usize, _: Vec<bmux_html_parser::Attribute>) {}

    fn remove_from_parent(&mut self, node: &usize) {
        self.parents[*node - 1] = None;
    }

    fn reparent_children(&mut self, _: &usize, _: &usize) {}

    fn set_quirks_mode(&mut self, _: bmux_html_parser::QuirksMode) {}
}

#[test]
#[ignore = "benchmark: run with --release --ignored --nocapture"]
fn tree_builder_throughput() {
    let input = document(32 << 20).replace(['\u{e9}'], "e");
    let megabytes = input.len() as f64 / (1024.0 * 1024.0);
    let start = Instant::now();
    let links =
        bmux_html_parser::parse_document_str(Links::default(), &input, ParseOpts::default());
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "tree builder without a DOM: {megabytes:.1} MiB, {} nodes in {elapsed:.3}s = {:.0} MiB/s",
        links.parents.len(),
        megabytes / elapsed
    );
}
