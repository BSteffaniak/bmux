//! The stylesheet object model: rules built from the syntax tree.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::media::{ContainerCondition, MediaQueryList, parse_container_condition};
use crate::properties::PropertyDeclarationBlock;
use crate::properties::custom::{CustomValue, trim};
use crate::properties::keywords::FontDisplay;
use crate::properties::values::{FontFamily, FontFamilyList, FontStyle};
use crate::selectors::{
    Combinator, Compound, Namespaces, Selector, SelectorContext, SelectorList, SimpleSelector,
    parse_selector_list,
};
use crate::split::ParsedPart;
use crate::supports::SupportsCondition;
use crate::syntax::parser::parse_component_values_with_errors;
use crate::syntax::{
    AtRule, BlockItem, BlockKind, ComponentValue, Cursor, QualifiedRule, Rule, RuleListItem, Token,
    TokenizerOptions, parse_block_contents, parse_component_values, parse_stylesheet_values,
    preprocess,
};
use crate::values::numeric::{parse_number, parse_percentage};

/// The origin of a stylesheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Origin {
    /// The user agent's default styles.
    UserAgent,
    /// The user's styles.
    User,
    /// The document's styles.
    Author,
}

/// A cascade layer name (`a.b` is `["a", "b"]`).
pub type LayerName = Vec<Arc<str>>;

/// A style rule.
#[derive(Debug, Clone, PartialEq)]
pub struct StyleRule {
    /// The selectors, with nesting already resolved.
    pub selectors: SelectorList,
    /// The declarations.
    pub declarations: Arc<PropertyDeclarationBlock>,
    /// Nested rules (style rules and conditional group rules).
    pub rules: Vec<CssRule>,
}

/// An `@import` rule.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportRule {
    /// The URL as written.
    pub url: String,
    /// The layer: `None` for unlayered, `Some(None)` for an anonymous `layer`.
    pub layer: Option<Option<LayerName>>,
    /// The `supports()` condition result, if one was given.
    pub supports: Option<bool>,
    /// The media queries.
    pub media: MediaQueryList,
    /// The imported stylesheet, when the host resolved it.
    pub stylesheet: Option<Arc<Stylesheet>>,
}

/// A `@font-face` source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontFaceSource {
    /// `url()` with optional `format()` and `tech()` hints.
    Url {
        /// The URL.
        url: String,
        /// The format hint.
        format: Option<String>,
        /// Technology hints.
        tech: Vec<String>,
    },
    /// `local()`.
    Local(String),
}

/// A `@font-face` rule.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FontFaceRule {
    /// `font-family`.
    pub family: Option<Arc<str>>,
    /// `src`.
    pub sources: Vec<FontFaceSource>,
    /// `font-style`.
    pub style: Option<FontStyle>,
    /// `font-weight` range.
    pub weight: Option<(f32, f32)>,
    /// `font-stretch` range (percentages).
    pub stretch: Option<(f32, f32)>,
    /// `unicode-range` ranges.
    pub unicode_range: Vec<(u32, u32)>,
    /// `font-display`.
    pub display: FontDisplay,
}

/// One keyframe of `@keyframes`.
#[derive(Debug, Clone, PartialEq)]
pub struct Keyframe {
    /// Offsets in 0..=1.
    pub offsets: Vec<f32>,
    /// The declarations (`!important` ones are dropped).
    pub declarations: Arc<PropertyDeclarationBlock>,
}

/// A `@keyframes` rule.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyframesRule {
    /// The animation name.
    pub name: Arc<str>,
    /// The keyframes in source order.
    pub keyframes: Vec<Keyframe>,
}

/// A `@property` rule.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyRule {
    /// The custom property name.
    pub name: Arc<str>,
    /// The `syntax` descriptor.
    pub syntax: String,
    /// `inherits`.
    pub inherits: bool,
    /// `initial-value`.
    pub initial_value: Option<Arc<CustomValue>>,
}

/// A rule.
#[derive(Debug, Clone, PartialEq)]
pub enum CssRule {
    /// A style rule.
    Style(Arc<StyleRule>),
    /// `@media`.
    Media(MediaQueryList, Vec<Self>),
    /// `@supports` with its evaluated result.
    Supports(bool, Vec<Self>),
    /// `@import`.
    Import(Box<ImportRule>),
    /// `@layer name? { ... }` (`None` is anonymous).
    LayerBlock(Option<LayerName>, Vec<Self>),
    /// `@layer a, b;`.
    LayerStatement(Vec<LayerName>),
    /// `@container name? condition { ... }`.
    Container(Option<Arc<str>>, Arc<ContainerCondition>, Vec<Self>),
    /// `@font-face`.
    FontFace(Box<FontFaceRule>),
    /// `@keyframes`.
    Keyframes(Arc<KeyframesRule>),
    /// `@property`.
    Property(Arc<PropertyRule>),
    /// `@page`.
    Page(Arc<crate::page::PageRule>),
    /// `@starting-style` contents (kept, not applied by the cascade).
    StartingStyle(Vec<Self>),
}

impl CssRule {
    /// The rules in this one, if it is a group of them.
    const fn contents_mut(&mut self) -> Option<&mut Vec<Self>> {
        match self {
            Self::Media(_, rules)
            | Self::Supports(_, rules)
            | Self::LayerBlock(_, rules)
            | Self::Container(_, _, rules)
            | Self::StartingStyle(rules) => Some(rules),
            _ => None,
        }
    }
}

/// Resolves `@import` URLs to stylesheet text.
pub trait ImportResolver {
    /// The text of the stylesheet at `url`, or `None` when unavailable.
    fn resolve(&mut self, url: &str) -> Option<String>;
}

/// Options for parsing a stylesheet.
#[derive(Default)]
pub struct ParseOptions<'a> {
    /// Fetches `@import`ed stylesheets.
    pub import_resolver: Option<&'a mut dyn ImportResolver>,
}

impl std::fmt::Debug for ParseOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParseOptions")
            .field("import_resolver", &self.import_resolver.is_some())
            .finish()
    }
}

/// A parsed stylesheet.
#[derive(Debug, Clone, PartialEq)]
pub struct Stylesheet {
    /// The origin.
    pub origin: Origin,
    /// The top-level rules.
    pub rules: Vec<CssRule>,
    /// Declared namespaces.
    pub namespaces: Namespaces,
}

const MAX_IMPORT_DEPTH: usize = 16;
const MAX_RULE_DEPTH: usize = 64;

struct SheetParser<'o, 'r> {
    source: String,
    namespaces: Namespaces,
    resolver: Option<&'o mut (dyn ImportResolver + 'r)>,
    import_depth: usize,
    visited: BTreeSet<String>,
}

impl Stylesheet {
    /// Parses stylesheet text.
    #[must_use]
    pub fn parse(text: &str, origin: Origin, options: &mut ParseOptions<'_>) -> Self {
        let resolver = options.import_resolver.as_deref_mut();
        Self::parse_nested(text, origin, resolver, 0, BTreeSet::new())
    }

    /// Parses stylesheet bytes, decoding them per CSS Syntax 3 section 3.2.
    #[must_use]
    pub fn parse_bytes(
        bytes: &[u8],
        protocol_encoding: Option<&str>,
        environment_encoding: Option<&str>,
        origin: Origin,
        options: &mut ParseOptions<'_>,
    ) -> Self {
        let (text, _) =
            crate::syntax::decode_stylesheet_bytes(bytes, protocol_encoding, environment_encoding);
        Self::parse(&text, origin, options)
    }

    /// The sheet of a text whose parts ([`crate::split_stylesheet`]) were parsed to `parts`.
    #[must_use]
    pub fn joined(origin: Origin, parts: impl IntoIterator<Item = ParsedPart>) -> Self {
        let mut rules: Vec<CssRule> = Vec::new();
        for part in parts {
            let mut more = part.sheet.rules.into_iter();
            if part.continues
                && let Some(group) = rules.last_mut().and_then(CssRule::contents_mut)
                && let Some(mut first) = more.next()
                && let Some(contents) = first.contents_mut()
            {
                group.append(contents);
            }
            rules.extend(more);
        }
        Self {
            origin,
            rules,
            namespaces: Namespaces::default(),
        }
    }

    fn parse_nested<'r>(
        text: &str,
        origin: Origin,
        resolver: Option<&mut (dyn ImportResolver + 'r)>,
        import_depth: usize,
        visited: BTreeSet<String>,
    ) -> Self {
        let source = preprocess(text).into_owned();
        let values = parse_component_values(&source);
        let items = parse_stylesheet_values(&values);
        let mut parser = SheetParser {
            source,
            namespaces: Namespaces::default(),
            resolver,
            import_depth,
            visited,
        };
        let rules = parser.top_level(&items, origin);
        Self {
            origin,
            rules,
            namespaces: parser.namespaces,
        }
    }
}

impl SheetParser<'_, '_> {
    fn top_level(&mut self, items: &[RuleListItem], origin: Origin) -> Vec<CssRule> {
        let mut rules = Vec::new();
        // Whether `@import` / `@namespace` are still allowed.
        let mut imports_allowed = true;
        let mut namespaces_allowed = true;
        for item in items {
            let RuleListItem::Rule(rule) = item else {
                continue;
            };
            if let Rule::At(at) = rule {
                let name = at.name.to_ascii_lowercase();
                match name.as_str() {
                    "charset" => continue,
                    "import" => {
                        if imports_allowed && let Some(import) = self.import(at, origin) {
                            rules.push(CssRule::Import(Box::new(import)));
                        }
                        continue;
                    }
                    "namespace" => {
                        if namespaces_allowed {
                            self.namespace(at);
                        }
                        imports_allowed = false;
                        continue;
                    }
                    "layer" if at.block.is_none() => {
                        // Layer statements may precede imports.
                        if let Some(rule) = self.at_rule(at, None, 0) {
                            rules.push(rule);
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            imports_allowed = false;
            namespaces_allowed = false;
            match rule {
                Rule::Qualified(qualified) => rules.extend(self.style_rule(qualified, None, 0)),
                Rule::At(at) => rules.extend(self.at_rule(at, None, 0)),
            }
        }
        rules
    }

    fn namespace(&mut self, at: &AtRule) {
        let mut cursor = Cursor::new(&at.prelude);
        let prefix = cursor.expect_ident().ok().map(str::to_string);
        let Ok(url) = cursor.expect_url_or_string() else {
            return;
        };
        if !cursor.is_exhausted() || at.block.is_some() {
            return;
        }
        match prefix {
            Some(prefix) => {
                self.namespaces.prefixes.insert(prefix, url);
            }
            None => self.namespaces.default = Some(url),
        }
    }

    fn import(&mut self, at: &AtRule, origin: Origin) -> Option<ImportRule> {
        if at.block.is_some() {
            return None;
        }
        let mut cursor = Cursor::new(&at.prelude);
        let url = cursor.expect_url_or_string().ok()?;
        let layer = if cursor.expect_ident_matching("layer").is_ok() {
            Some(None)
        } else {
            cursor
                .parse_function("layer", parse_layer_name)
                .ok()
                .map(Some)
        };
        let supports = cursor
            .try_parse(|c| {
                let function = c.expect_function()?;
                if function.name.eq_ignore_ascii_case("supports") {
                    Ok(function)
                } else {
                    Err(c.error("supports()"))
                }
            })
            .ok()
            .map(|function| {
                let mut inner = Cursor::of_function(function);
                let namespaces = self.namespaces.clone();
                inner
                    .try_parse(|c| {
                        let condition = SupportsCondition::parse(c, &namespaces)?;
                        c.expect_exhausted()?;
                        Ok::<_, crate::syntax::ParseError>(condition.evaluate())
                    })
                    .unwrap_or_else(|_| {
                        // `supports(decl)` without extra parentheses.
                        let mut inner = Cursor::of_function(function);
                        let wrapped = vec![ComponentValue::Block(crate::syntax::SimpleBlock {
                            kind: BlockKind::Paren,
                            contents: inner.remaining().to_vec(),
                            span: function.span,
                        })];
                        inner.skip_to_end();
                        let mut cursor = Cursor::new(&wrapped);
                        SupportsCondition::parse(&mut cursor, &namespaces)
                            .is_ok_and(|c| c.evaluate())
                    })
            });
        let media = if cursor.is_exhausted() {
            MediaQueryList::default()
        } else {
            MediaQueryList::parse(&mut cursor)
        };
        let stylesheet = if supports != Some(false)
            && self.import_depth < MAX_IMPORT_DEPTH
            && !self.visited.contains(&url)
            && let Some(resolver) = self.resolver.as_deref_mut()
            && let Some(text) = resolver.resolve(&url)
        {
            let mut visited = self.visited.clone();
            visited.insert(url.clone());
            Some(Arc::new(Stylesheet::parse_nested(
                &text,
                origin,
                self.resolver.as_deref_mut(),
                self.import_depth + 1,
                visited,
            )))
        } else {
            None
        };
        Some(ImportRule {
            url,
            layer,
            supports,
            media,
            stylesheet,
        })
    }

    /// Parses a style rule's prelude and block. `parent` is the enclosing style rule's
    /// selectors for nested rules.
    fn style_rule(
        &mut self,
        rule: &QualifiedRule,
        parent: Option<&SelectorList>,
        depth: usize,
    ) -> Option<CssRule> {
        if depth > MAX_RULE_DEPTH {
            return None;
        }
        let mut cursor = Cursor::new(&rule.prelude);
        let context = SelectorContext::new(&self.namespaces);
        let selectors = match parent {
            None => {
                let list = parse_selector_list(&mut cursor, context).ok()?;
                cursor.expect_exhausted().ok()?;
                SelectorList(
                    list.selectors()
                        .iter()
                        .map(|s| s.resolve_nesting(None))
                        .collect(),
                )
            }
            Some(parent) => parse_nested_selectors(&rule.prelude, &self.namespaces, parent)?,
        };
        let items = parse_block_contents(&rule.block.contents);
        let (declarations, rules) = self.block(&items, &selectors, depth);
        Some(CssRule::Style(Arc::new(StyleRule {
            selectors,
            declarations: Arc::new(declarations),
            rules,
        })))
    }

    /// Splits a style block's contents into declarations and nested rules.
    fn block(
        &mut self,
        items: &[BlockItem],
        selectors: &SelectorList,
        depth: usize,
    ) -> (PropertyDeclarationBlock, Vec<CssRule>) {
        let mut declarations = PropertyDeclarationBlock::new();
        let mut rules = Vec::new();
        for item in items {
            match item {
                BlockItem::Declaration(declaration) => {
                    declarations.push_parsed(declaration);
                }
                BlockItem::Rule(Rule::Qualified(rule)) => {
                    rules.extend(self.style_rule(rule, Some(selectors), depth + 1));
                }
                BlockItem::Rule(Rule::At(at)) => {
                    rules.extend(self.at_rule(at, Some(selectors), depth + 1));
                }
                BlockItem::Invalid(_) => {}
            }
        }
        (declarations, rules)
    }

    /// The rules of a group rule's block. Inside a style rule (`parent`), declarations apply
    /// to the parent selectors.
    fn group_contents(
        &mut self,
        block: &crate::syntax::SimpleBlock,
        parent: Option<&SelectorList>,
        depth: usize,
    ) -> Vec<CssRule> {
        if depth > MAX_RULE_DEPTH {
            return Vec::new();
        }
        match parent {
            None => {
                let items = crate::syntax::parse_rule_list(&block.contents);
                let mut rules = Vec::new();
                for item in &items {
                    if let RuleListItem::Rule(rule) = item {
                        match rule {
                            Rule::Qualified(q) => rules.extend(self.style_rule(q, None, depth + 1)),
                            Rule::At(at) => rules.extend(self.at_rule(at, None, depth + 1)),
                        }
                    }
                }
                rules
            }
            Some(parent) => {
                let items = parse_block_contents(&block.contents);
                let (declarations, mut nested) = self.block(&items, parent, depth);
                if !declarations.is_empty() {
                    nested.insert(
                        0,
                        CssRule::Style(Arc::new(StyleRule {
                            selectors: parent.clone(),
                            declarations: Arc::new(declarations),
                            rules: Vec::new(),
                        })),
                    );
                }
                nested
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    // One arm per at-rule.
    fn at_rule(
        &mut self,
        at: &AtRule,
        parent: Option<&SelectorList>,
        depth: usize,
    ) -> Option<CssRule> {
        let name = at.name.to_ascii_lowercase();
        let mut prelude = Cursor::new(&at.prelude);
        match (name.as_str(), &at.block) {
            ("media", Some(block)) => {
                let queries = if prelude.is_exhausted() {
                    MediaQueryList::default()
                } else {
                    MediaQueryList::parse(&mut prelude)
                };
                Some(CssRule::Media(
                    queries,
                    self.group_contents(block, parent, depth),
                ))
            }
            ("supports", Some(block)) => {
                let condition = SupportsCondition::parse(&mut prelude, &self.namespaces).ok()?;
                prelude.expect_exhausted().ok()?;
                Some(CssRule::Supports(
                    condition.evaluate(),
                    self.group_contents(block, parent, depth),
                ))
            }
            ("layer", Some(block)) => {
                let name = if prelude.is_exhausted() {
                    None
                } else {
                    let name = parse_layer_name(&mut prelude).ok()?;
                    prelude.expect_exhausted().ok()?;
                    Some(name)
                };
                Some(CssRule::LayerBlock(
                    name,
                    self.group_contents(block, parent, depth),
                ))
            }
            ("layer", None) => {
                if parent.is_some() {
                    return None;
                }
                let names = prelude.parse_comma_separated(parse_layer_name).ok()?;
                Some(CssRule::LayerStatement(names))
            }
            ("container", Some(block)) => {
                let name = prelude
                    .try_parse(|c| {
                        let ident = c.expect_ident()?;
                        let lower = ident.to_ascii_lowercase();
                        if matches!(lower.as_str(), "not" | "and" | "or" | "none") {
                            return Err(c.error("reserved container name"));
                        }
                        // A name must be followed by a condition.
                        if c.is_exhausted() {
                            return Err(c.error("missing condition"));
                        }
                        Ok(Arc::<str>::from(ident))
                    })
                    .ok();
                let condition = parse_container_condition(&mut prelude).ok()?;
                prelude.expect_exhausted().ok()?;
                Some(CssRule::Container(
                    name,
                    Arc::new(condition),
                    self.group_contents(block, parent, depth),
                ))
            }
            ("starting-style", Some(block)) => Some(CssRule::StartingStyle(
                self.group_contents(block, parent, depth),
            )),
            ("font-face", Some(block)) if parent.is_none() => {
                Some(CssRule::FontFace(Box::new(self.font_face(block))))
            }
            ("keyframes" | "-webkit-keyframes", Some(block)) if parent.is_none() => {
                let name = match prelude.next() {
                    Some(ComponentValue::Token(Token::Ident(name), _)) => {
                        if matches!(
                            name.to_ascii_lowercase().as_str(),
                            "none" | "initial" | "inherit" | "unset" | "default"
                        ) {
                            return None;
                        }
                        name.clone()
                    }
                    Some(ComponentValue::Token(Token::QuotedString(name), _)) => name.clone(),
                    _ => return None,
                };
                prelude.expect_exhausted().ok()?;
                Some(CssRule::Keyframes(Arc::new(KeyframesRule {
                    name: Arc::from(name.as_str()),
                    keyframes: keyframes(block),
                })))
            }
            ("property", Some(block)) if parent.is_none() => {
                let name = prelude.expect_ident().ok()?;
                if !name.starts_with("--") {
                    return None;
                }
                let name = Arc::<str>::from(name);
                prelude.expect_exhausted().ok()?;
                property_rule(name, block).map(|rule| CssRule::Property(Arc::new(rule)))
            }
            ("page", Some(block)) if parent.is_none() => {
                crate::page::parse_page_rule(&at.prelude, &block.contents)
                    .map(|rule| CssRule::Page(Arc::new(rule)))
            }
            _ => None,
        }
    }

    fn font_face(&self, block: &crate::syntax::SimpleBlock) -> FontFaceRule {
        let mut rule = FontFaceRule::default();
        for item in parse_block_contents(&block.contents) {
            let BlockItem::Declaration(declaration) = item else {
                continue;
            };
            let value = trim(&declaration.value);
            let mut cursor = Cursor::new(value);
            match declaration.name.to_ascii_lowercase().as_str() {
                "font-family" => {
                    if let Ok(list) = FontFamilyList::parse(&mut cursor)
                        && list.0.len() == 1
                        && let FontFamily::Named(name) = &list.0[0]
                    {
                        rule.family = Some(name.clone());
                    }
                }
                "src" => {
                    if let Ok(sources) = cursor.parse_comma_separated(parse_font_source) {
                        rule.sources = sources;
                    }
                }
                "font-style" => {
                    if let Ok(style) = FontStyle::parse(&mut cursor) {
                        rule.style = Some(style);
                    }
                }
                "font-weight" => {
                    let weight = |c: &mut Cursor<'_>| -> Option<f32> {
                        if c.expect_ident_matching("normal").is_ok() {
                            return Some(400.0);
                        }
                        if c.expect_ident_matching("bold").is_ok() {
                            return Some(700.0);
                        }
                        parse_number(c).ok().map(crate::properties::f64_to_f32)
                    };
                    if let Some(low) = weight(&mut cursor) {
                        let high = weight(&mut cursor).unwrap_or(low);
                        rule.weight = Some((low.min(high), low.max(high)));
                    }
                }
                "font-stretch" => {
                    if let Ok(low) = crate::properties::values::parse_font_stretch(&mut cursor) {
                        let high = crate::properties::values::parse_font_stretch(&mut cursor)
                            .unwrap_or(low);
                        rule.stretch = Some((low.min(high), low.max(high)));
                    }
                }
                "unicode-range" => {
                    // Re-tokenize the source text with unicode-range tokens enabled.
                    if let Some(span) = declaration.value_span() {
                        let text = span.slice(&self.source);
                        let (values, _) = parse_component_values_with_errors(
                            text,
                            TokenizerOptions {
                                unicode_range_tokens: true,
                            },
                        );
                        let mut c = Cursor::new(&values);
                        if let Ok(ranges) = c.parse_comma_separated(|c| match c.next_token()? {
                            Token::UnicodeRange { start, end }
                                if start <= end && *end <= 0x10_FFFF =>
                            {
                                Ok((*start, *end))
                            }
                            _ => Err(c.error("unicode range")),
                        }) {
                            rule.unicode_range = ranges;
                        }
                    }
                }
                "font-display" => {
                    if let Ok(display) = FontDisplay::parse(&mut cursor) {
                        rule.display = display;
                    }
                }
                _ => {}
            }
        }
        rule
    }
}

fn parse_font_source(cursor: &mut Cursor<'_>) -> crate::syntax::ParseResult<FontFaceSource> {
    if let Ok(name) = cursor.parse_function("local", |c| {
        if let Ok(string) = c.expect_string() {
            return Ok(string.to_string());
        }
        let mut words = Vec::new();
        while let Ok(word) = c.expect_ident() {
            words.push(word.to_string());
        }
        if words.is_empty() {
            return Err(c.error("local() name"));
        }
        Ok(words.join(" "))
    }) {
        return Ok(FontFaceSource::Local(name));
    }
    let url = cursor.expect_url()?;
    let mut format = None;
    let mut tech = Vec::new();
    loop {
        if let Ok(value) = cursor.parse_function("format", |c| {
            if let Ok(s) = c.expect_string() {
                return Ok(s.to_string());
            }
            c.expect_ident().map(str::to_string)
        }) {
            format = Some(value);
            continue;
        }
        if let Ok(values) = cursor.parse_function("tech", |c| {
            c.parse_comma_separated(|c| c.expect_ident().map(str::to_string))
        }) {
            tech = values;
            continue;
        }
        break;
    }
    Ok(FontFaceSource::Url { url, format, tech })
}

fn keyframes(block: &crate::syntax::SimpleBlock) -> Vec<Keyframe> {
    let mut out = Vec::new();
    for item in crate::syntax::parse_rule_list(&block.contents) {
        let RuleListItem::Rule(Rule::Qualified(rule)) = item else {
            continue;
        };
        let mut cursor = Cursor::new(&rule.prelude);
        let Ok(offsets) = cursor.parse_comma_separated(|c| {
            if c.expect_ident_matching("from").is_ok() {
                return Ok(0.0);
            }
            if c.expect_ident_matching("to").is_ok() {
                return Ok(1.0);
            }
            let percent = parse_percentage(c)?;
            if !(0.0..=100.0).contains(&percent) {
                return Err(c.error("keyframe offset out of range"));
            }
            Ok(crate::properties::f64_to_f32(percent / 100.0))
        }) else {
            continue;
        };
        let mut declarations = PropertyDeclarationBlock::new();
        for item in parse_block_contents(&rule.block.contents) {
            if let BlockItem::Declaration(declaration) = item
                && !declaration.important
            {
                declarations.push_parsed(&declaration);
            }
        }
        out.push(Keyframe {
            offsets,
            declarations: Arc::new(declarations),
        });
    }
    out
}

fn property_rule(name: Arc<str>, block: &crate::syntax::SimpleBlock) -> Option<PropertyRule> {
    let mut syntax = None;
    let mut inherits = None;
    let mut initial_value = None;
    for item in parse_block_contents(&block.contents) {
        let BlockItem::Declaration(declaration) = item else {
            continue;
        };
        let value = trim(&declaration.value);
        let mut cursor = Cursor::new(value);
        match declaration.name.to_ascii_lowercase().as_str() {
            "syntax" => syntax = cursor.expect_string().ok().map(str::to_string),
            "inherits" => {
                inherits = match cursor
                    .expect_ident()
                    .ok()
                    .map(str::to_ascii_lowercase)
                    .as_deref()
                {
                    Some("true") => Some(true),
                    Some("false") => Some(false),
                    _ => None,
                };
            }
            "initial-value" => initial_value = Some(Arc::new(CustomValue::new(value))),
            _ => {}
        }
    }
    let syntax = syntax?;
    let inherits = inherits?;
    if syntax.trim() != "*" && initial_value.is_none() {
        return None;
    }
    Some(PropertyRule {
        name,
        syntax,
        inherits,
        initial_value,
    })
}

fn parse_layer_name(cursor: &mut Cursor<'_>) -> crate::syntax::ParseResult<LayerName> {
    let mut name = vec![Arc::<str>::from(cursor.expect_ident()?)];
    loop {
        let state = cursor.state();
        // `.` and the next identifier must be adjacent.
        if let (
            Some(ComponentValue::Token(Token::Delim('.'), _)),
            Some(ComponentValue::Token(Token::Ident(part), _)),
        ) = (
            cursor.next_including_whitespace(),
            cursor.next_including_whitespace(),
        ) {
            name.push(Arc::from(part.as_str()));
        } else {
            cursor.reset(state);
            break;
        }
    }
    if name.iter().any(|part| {
        matches!(
            part.to_ascii_lowercase().as_str(),
            "initial" | "inherit" | "unset" | "revert" | "revert-layer"
        )
    }) {
        return Err(cursor.error("reserved layer name"));
    }
    Ok(name)
}

/// Parses the selectors of a nested style rule: each is a relative selector, made explicit by
/// prefixing `&` (with a descendant combinator unless it starts with one), then resolved
/// against the parent.
fn parse_nested_selectors(
    prelude: &[ComponentValue],
    namespaces: &Namespaces,
    parent: &SelectorList,
) -> Option<SelectorList> {
    let context = SelectorContext::new(namespaces);
    let mut selectors = Vec::new();
    for part in prelude.split(|v| v.is_token(&Token::Comma)) {
        let part = trim(part);
        let leading = match part.first() {
            Some(ComponentValue::Token(Token::Delim('>'), _)) => Some(Combinator::Child),
            Some(ComponentValue::Token(Token::Delim('+'), _)) => Some(Combinator::NextSibling),
            Some(ComponentValue::Token(Token::Delim('~'), _)) => {
                Some(Combinator::SubsequentSibling)
            }
            _ => None,
        };
        let rest = if leading.is_some() { &part[1..] } else { part };
        let mut cursor = Cursor::new(rest);
        let list = parse_selector_list(&mut cursor, context).ok()?;
        cursor.expect_exhausted().ok()?;
        let selector = list.selectors().first()?.clone();
        let selector = if leading.is_none()
            && selector
                .flags
                .contains(crate::selectors::SelectorFlags::NESTING)
        {
            selector
        } else {
            // Prepend `& <combinator>`.
            let mut compounds = selector.compounds.clone();
            if let Some(last) = compounds.last_mut() {
                last.combinator = Some(leading.unwrap_or(Combinator::Descendant));
            }
            compounds.push(Compound {
                simple: vec![SimpleSelector::Nesting],
                combinator: None,
            });
            Selector::from_compounds(compounds, selector.pseudo_element)
        };
        selectors.push(selector.resolve_nesting(Some(parent)));
    }
    Some(SelectorList(selectors.into()))
}
