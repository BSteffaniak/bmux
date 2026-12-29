//! Finds what a document will need in its source, before it is parsed (HTML's speculative
//! parser), so that all of it loads at once instead of each when the page comes to it.
//!
//! It only starts loads the elements ask for later themselves; what it misses or cannot tell is
//! fetched then.

use bmux_html_parser::tokenizer::{
    SinkResult, State, Tag, TagKind, Token, TokenSink, Tokenizer, TokenizerOpts,
};
use bmux_html_parser::{Position, tokenizer::RunResult};
use bmux_web_fetch::{Destination, Url};

use crate::assets::AssetLoader;

/// Starts to load the stylesheets, scripts (with `scripting`) and images of `source`.
pub fn scan(source: &str, assets: &AssetLoader, scripting: bool) {
    let mut scan = Scan::new(assets.clone(), scripting);
    scan.feed(source);
    scan.end();
}

/// A [`scan`] of a source that comes in pieces.
pub struct Scan(Tokenizer<Scanner>);

impl Scan {
    pub fn new(assets: AssetLoader, scripting: bool) -> Self {
        Self(Tokenizer::new(
            Scanner {
                assets,
                scripting,
                base: None,
                templates: 0,
                module: None,
            },
            TokenizerOpts::default(),
        ))
    }

    pub fn feed(&mut self, piece: &str) {
        self.0.feed(piece);
        self.run();
    }

    fn end(&mut self) {
        self.0.end();
        self.run();
    }

    fn run(&mut self) {
        while self.0.run() == RunResult::Script {}
    }
}

struct Scanner {
    assets: AssetLoader,
    scripting: bool,
    /// What `<base href>` says.
    base: Option<Url>,
    /// How many templates are open: nothing in them loads.
    templates: usize,
    /// The text of the inline module being read.
    module: Option<String>,
}

fn has_token(tag: &Tag, name: &str, token: &str) -> bool {
    tag.attr(name).is_some_and(|value| {
        value
            .split_ascii_whitespace()
            .any(|t| t.eq_ignore_ascii_case(token))
    })
}

fn is(tag: &Tag, name: &str, value: &str) -> bool {
    tag.attr(name)
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(value))
}

impl Scanner {
    fn url(&self, href: &str) -> Option<String> {
        let href = href.trim();
        if href.is_empty() {
            return None;
        }
        Some(self.base.as_ref().map_or_else(
            || self.assets.resolve_href(href),
            |base| {
                base.join(href)
                    .map_or_else(|_| href.to_string(), Url::into_string)
            },
        ))
    }

    fn load(&self, tag: &Tag, name: &str, destination: Destination) {
        if let Some(url) = tag.attr(name).and_then(|href| self.url(href)) {
            let _ = self
                .assets
                .load_ahead(&url, destination, tag.attr("crossorigin"));
        }
    }

    #[cfg_attr(
        not(any(feature = "bmux_js", feature = "quickjs")),
        allow(clippy::unused_self, clippy::missing_const_for_fn)
    )]
    fn load_module(&self, url: &str, crossorigin: Option<&str>) {
        #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
        let _ = self.assets.load_module_ahead(url, crossorigin);
        #[cfg(not(any(feature = "bmux_js", feature = "quickjs")))]
        let _ = (url, crossorigin);
    }

    fn script(&mut self, tag: &Tag) {
        let kind = tag.attr("type").unwrap_or_default().trim();
        if kind.eq_ignore_ascii_case("module") {
            match tag.attr("src") {
                Some(src) => {
                    if let Some(url) = self.url(src) {
                        self.load_module(&url, tag.attr("crossorigin"));
                    }
                }
                None => self.module = Some(String::new()),
            }
        } else if (kind.is_empty() || kind.to_ascii_lowercase().ends_with("javascript"))
            && tag.attr("nomodule").is_none()
        {
            self.load(tag, "src", Destination::Script);
        }
    }

    fn link(&self, tag: &Tag) {
        if has_token(tag, "rel", "stylesheet") {
            // (A layout asks for those of other media when they apply.)
            let is_for_all = tag.attr("media").is_none_or(|media| {
                let media = media.trim();
                media.is_empty()
                    || media.eq_ignore_ascii_case("all")
                    || media.eq_ignore_ascii_case("screen")
            });
            if is_for_all && !has_token(tag, "rel", "alternate") && tag.attr("disabled").is_none() {
                self.load(tag, "href", Destination::Style);
            }
        } else if self.scripting && has_token(tag, "rel", "modulepreload") {
            // (Imports are what it is for, and they have no `crossorigin` of their own.)
            if let Some(url) = tag.attr("href").and_then(|href| self.url(href)) {
                self.load_module(&url, None);
            }
        } else if self.scripting && has_token(tag, "rel", "preload") && is(tag, "as", "script") {
            self.load(tag, "href", Destination::Script);
        }
    }

    fn start(&mut self, tag: &Tag) -> SinkResult {
        let loads = self.templates == 0;
        match tag.name.as_str() {
            "template" => self.templates += 1,
            "base" if loads && self.base.is_none() => {
                self.base = tag
                    .attr("href")
                    .and_then(|href| Url::parse(self.assets.base()).ok()?.join(href.trim()).ok());
            }
            "script" => {
                if loads && self.scripting {
                    self.script(tag);
                }
                return SinkResult::SwitchTo(State::ScriptData);
            }
            "link" if loads => self.link(tag),
            "img" if loads && !is(tag, "loading", "lazy") => {
                self.load(tag, "src", Destination::Image);
            }
            "style" | "xmp" | "iframe" | "noembed" | "noframes" => {
                return SinkResult::SwitchTo(State::Rawtext);
            }
            "noscript" if self.scripting => return SinkResult::SwitchTo(State::Rawtext),
            "title" | "textarea" => return SinkResult::SwitchTo(State::Rcdata),
            _ => {}
        }
        SinkResult::Continue
    }

    fn end(&mut self, tag: &Tag) {
        match tag.name.as_str() {
            "template" => self.templates = self.templates.saturating_sub(1),
            "script" => {
                let Some(text) = self.module.take() else {
                    return;
                };
                #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
                for specifier in bmux_web_api::static_imports(&text) {
                    if ["/", "./", "../"]
                        .iter()
                        .any(|start| specifier.starts_with(start))
                        && let Some(url) = self.url(&specifier)
                    {
                        self.load_module(&url, None);
                    }
                }
                #[cfg(not(any(feature = "bmux_js", feature = "quickjs")))]
                drop(text);
            }
            _ => {}
        }
    }
}

impl TokenSink for Scanner {
    fn process_token(&mut self, token: Token<'_>, _position: Position) -> SinkResult {
        match token {
            Token::Tag(tag) if tag.kind == TagKind::Start => return self.start(&tag),
            Token::Tag(tag) => self.end(&tag),
            Token::Characters(text) => {
                if let Some(module) = &mut self.module {
                    module.push_str(text);
                }
            }
            _ => {}
        }
        SinkResult::Continue
    }
}
