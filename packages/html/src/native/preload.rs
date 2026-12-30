//! Finds what a document will need in its source, before it is parsed (HTML's speculative
//! parser), so that all of it loads at once instead of each when the page comes to it.
//!
//! It only starts loads the elements ask for later themselves; what it misses or cannot tell is
//! fetched then.

use std::sync::Arc;

use bmux_html_parser::tokenizer::{
    SinkResult, State, Tag, TagKind, Token, TokenSink, Tokenizer, TokenizerOpts,
};
use bmux_html_parser::{Position, tokenizer::RunResult};
use bmux_web_fetch::{Destination, Url};

use crate::assets::{AssetLoader, MetaPolicies};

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
                before: Arc::default(),
                templates: 0,
                module: None,
                later: Some(Vec::new()),
                unseen: None,
                has_content: false,
            },
            TokenizerOpts::default(),
        ))
    }

    pub fn feed(&mut self, piece: &str) {
        self.0.feed(piece);
        self.run();
    }

    /// Whether there was text or an image to show.
    pub const fn has_content(&self) -> bool {
        self.0.sink.has_content
    }

    /// All of the source came.
    pub fn end(mut self) {
        self.0.end();
        self.run();
        self.0.sink.head_ended();
    }

    fn run(&mut self) {
        while self.0.run() == RunResult::Script {}
    }
}

/// The elements a head has; any other ends it.
const IN_HEAD: [&str; 11] = [
    "html", "head", "title", "meta", "base", "link", "style", "script", "noscript", "template",
    "basefont",
];

struct Scanner {
    assets: AssetLoader,
    scripting: bool,
    /// What `<base href>` says.
    base: Option<Url>,
    /// What the `<meta>` elements so far say.
    before: Arc<MetaPolicies>,
    /// How many templates are open: nothing in them loads.
    templates: usize,
    /// The text of the inline module being read.
    module: Option<String>,
    /// The scripts of the head that nothing waits for, until the head ended: its stylesheets
    /// go before them, wherever they are in it.
    later: Option<Vec<Later>>,
    /// Whether the text being read is not shown: that of the element it names.
    unseen: Option<String>,
    has_content: bool,
}

/// A script to load.
struct Later {
    url: String,
    crossorigin: Option<String>,
    /// The policies where it stands.
    before: Arc<MetaPolicies>,
    is_module: bool,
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
            let crossorigin = tag.attr("crossorigin");
            self.assets
                .scan_found(&self.before, &url, destination, crossorigin, false);
        }
    }

    fn load_script(&self, script: &Later) {
        self.assets.scan_found(
            &script.before,
            &script.url,
            Destination::Script,
            script.crossorigin.as_deref(),
            script.is_module,
        );
    }

    /// Loads a script that nothing waits for.
    fn load_later(&mut self, url: String, crossorigin: Option<&str>, is_module: bool) {
        let script = Later {
            url,
            crossorigin: crossorigin.map(str::to_string),
            before: Arc::clone(&self.before),
            is_module,
        };
        match &mut self.later {
            Some(later) => later.push(script),
            None => self.load_script(&script),
        }
    }

    fn head_ended(&mut self) {
        for script in self.later.take().unwrap_or_default() {
            self.load_script(&script);
        }
    }

    fn script(&mut self, tag: &Tag) {
        let kind = tag.attr("type").unwrap_or_default().trim();
        if kind.eq_ignore_ascii_case("module") {
            match tag.attr("src") {
                Some(src) => {
                    if let Some(url) = self.url(src) {
                        self.load_later(url, tag.attr("crossorigin"), true);
                    }
                }
                None => self.module = Some(String::new()),
            }
        } else if (kind.is_empty() || kind.to_ascii_lowercase().ends_with("javascript"))
            && tag.attr("nomodule").is_none()
        {
            if tag.attr("async").is_none() && tag.attr("defer").is_none() {
                self.load(tag, "src", Destination::Script);
            } else if let Some(url) = tag.attr("src").and_then(|src| self.url(src)) {
                self.load_later(url, tag.attr("crossorigin"), false);
            }
        }
    }

    fn link(&mut self, tag: &Tag) {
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
                self.load_later(url, None, true);
            }
        } else if self.scripting
            && has_token(tag, "rel", "preload")
            && is(tag, "as", "script")
            && let Some(url) = tag.attr("href").and_then(|href| self.url(href))
        {
            self.load_later(url, tag.attr("crossorigin"), false);
        }
    }

    /// (The document itself takes no policy from a body. Here it only keeps loads back.)
    fn meta(&mut self, tag: &Tag) {
        let Some(content) = tag.attr("content") else {
            return;
        };
        if is(tag, "http-equiv", "content-security-policy") {
            Arc::make_mut(&mut self.before).add_csp(content);
        }
        if is(tag, "name", "referrer") {
            Arc::make_mut(&mut self.before).add_referrer(content);
        }
    }

    fn start(&mut self, tag: &Tag) -> SinkResult {
        let loads = self.templates == 0;
        if loads && self.later.is_some() && !IN_HEAD.contains(&tag.name.as_str()) {
            self.head_ended();
        }
        match tag.name.as_str() {
            "template" => self.templates += 1,
            "base" if loads && self.base.is_none() => {
                self.base = tag
                    .attr("href")
                    .and_then(|href| Url::parse(self.assets.base()).ok()?.join(href.trim()).ok())
                    .filter(|base| self.assets.admits_base(&self.before, base));
            }
            "meta" if loads => self.meta(tag),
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
        if self.unseen.as_ref() == Some(&tag.name) {
            self.unseen = None;
        }
        match tag.name.as_str() {
            "head" => self.head_ended(),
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
                        self.load_later(url, None, true);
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
            Token::Tag(tag) if tag.kind == TagKind::Start => {
                self.has_content |= tag.name == "img" && self.templates == 0;
                let result = self.start(&tag);
                if tag.name != "textarea" && matches!(result, SinkResult::SwitchTo(_)) {
                    self.unseen = Some(tag.name);
                }
                return result;
            }
            Token::Tag(tag) => self.end(&tag),
            Token::Characters(text) => {
                if let Some(module) = &mut self.module {
                    module.push_str(text);
                }
                self.has_content |=
                    self.unseen.is_none() && self.templates == 0 && !text.trim_ascii().is_empty();
            }
            _ => {}
        }
        SinkResult::Continue
    }
}
