//! Diagram configuration from front matter (`config:`) and `%%{init: ...}%%` directives.
//!
//! Values are parsed into a [`ConfigValue`] tree by a small JSON5-ish parser (directives) and a
//! YAML subset parser (front matter), then the options this crate understands are read into
//! [`Config`]. Unknown keys are kept in [`Config::raw`]. Options that inject code or CSS
//! (`themeCSS`, `securityLevel: loose` callbacks) are never honoured.

use std::collections::BTreeMap;

/// A parsed configuration value.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ConfigValue {
    /// `null` or missing.
    #[default]
    Null,
    /// `true` / `false`.
    Bool(bool),
    /// A number.
    Number(f64),
    /// A string.
    String(String),
    /// A list.
    List(Vec<Self>),
    /// A map with sorted keys.
    Map(BTreeMap<String, Self>),
}

impl ConfigValue {
    /// Look up a key in a map value.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Map(map) => map.get(key),
            _ => None,
        }
    }

    /// The value as a string (numbers and booleans are formatted).
    #[must_use]
    pub fn as_string(&self) -> Option<String> {
        match self {
            Self::String(text) => Some(text.clone()),
            Self::Number(number) => Some(format_number(*number)),
            Self::Bool(value) => Some(value.to_string()),
            _ => None,
        }
    }

    /// The value as a number (numeric strings are parsed).
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(number) => Some(*number),
            Self::String(text) => text.trim().trim_end_matches("px").parse().ok(),
            _ => None,
        }
    }

    /// The value as a boolean (`"true"` strings are accepted).
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            Self::String(text) => match text.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    /// Deep-merge `other` into `self` (maps merge recursively, other values replace).
    pub fn merge(&mut self, other: Self) {
        match (self, other) {
            (Self::Map(base), Self::Map(over)) => {
                for (key, value) in over {
                    match base.get_mut(&key) {
                        Some(existing) => existing.merge(value),
                        None => {
                            base.insert(key, value);
                        }
                    }
                }
            }
            (slot, value) => *slot = value,
        }
    }
}

fn format_number(number: f64) -> String {
    if number.fract() == 0.0 && number.abs() < 1e15 {
        format!("{number:.0}")
    } else {
        format!("{number}")
    }
}

/// Built-in themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeName {
    /// Mermaid's default theme.
    #[default]
    Default,
    /// Dark backgrounds.
    Dark,
    /// Greyscale.
    Neutral,
    /// Greens.
    Forest,
    /// A neutral base meant to be customised with theme variables.
    Base,
}

impl ThemeName {
    /// Parse a theme name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "default" => Self::Default,
            "dark" => Self::Dark,
            "neutral" => Self::Neutral,
            "forest" => Self::Forest,
            "base" => Self::Base,
            _ => return None,
        })
    }
}

/// Edge curve interpolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CurveStyle {
    /// Uniform cubic B-spline through the control points (Mermaid's default).
    #[default]
    Basis,
    /// Straight polyline segments.
    Linear,
    /// Orthogonal steps.
    Step,
}

/// Options this crate understands; everything else is in [`Self::raw`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Config {
    /// Selected theme.
    pub theme: ThemeName,
    /// `themeVariables` overrides (camelCase names, CSS values).
    pub theme_variables: BTreeMap<String, String>,
    /// Diagram title from front matter.
    pub title: Option<String>,
    /// Edge curve for graph diagrams.
    pub curve: CurveStyle,
    /// `flowchart.nodeSpacing` / `nodeSpacing`, in pixels.
    pub node_spacing: Option<f64>,
    /// `flowchart.rankSpacing` / `rankSpacing`, in pixels.
    pub rank_spacing: Option<f64>,
    /// `flowchart.diagramPadding`, in pixels.
    pub diagram_padding: Option<f64>,
    /// `fontSize`, in pixels.
    pub font_size: Option<f64>,
    /// `sequence.mirrorActors`.
    pub mirror_actors: Option<bool>,
    /// `sequence.showSequenceNumbers`.
    pub show_sequence_numbers: bool,
    /// `wrap` (or the `%%{wrap}%%` directive).
    pub wrap: bool,
    /// `look` (`classic` / `handDrawn`); recorded, not rendered differently.
    pub look: Option<String>,
    /// `gantt.today` / `today`: the date gantt charts treat as today, in the chart's
    /// `dateFormat` or ISO `YYYY-MM-DD`. Nothing reads a clock.
    pub today: Option<String>,
    /// Today in milliseconds since 1970-01-01 UTC, supplied by the caller through
    /// [`crate::ParseOptions::today`]. Takes precedence over [`Self::today`].
    pub today_ms: Option<i64>,
    /// Every configuration value, merged.
    pub raw: ConfigValue,
}

impl Config {
    /// Apply a configuration tree (front matter `config:` or a directive's `init:`).
    pub fn apply(&mut self, value: ConfigValue) {
        self.raw.merge(value);
        let raw = self.raw.clone();
        if let Some(theme) = raw
            .get("theme")
            .and_then(ConfigValue::as_string)
            .and_then(|name| ThemeName::parse(&name))
        {
            self.theme = theme;
        }
        if let Some(ConfigValue::Map(vars)) = raw.get("themeVariables") {
            for (key, value) in vars {
                if let Some(text) = value.as_string() {
                    self.theme_variables.insert(key.clone(), text);
                }
            }
        }
        if let Some(size) = raw.get("fontSize").and_then(ConfigValue::as_f64) {
            self.font_size = Some(size);
        }
        if let Some(wrap) = raw.get("wrap").and_then(ConfigValue::as_bool) {
            self.wrap = wrap;
        }
        if let Some(look) = raw.get("look").and_then(ConfigValue::as_string) {
            self.look = Some(look);
        }
        if let Some(today) = raw
            .get("gantt")
            .and_then(|gantt| gantt.get("today"))
            .or_else(|| raw.get("today"))
            .and_then(ConfigValue::as_string)
        {
            self.today = Some(today);
        }
        for section in ["flowchart", "graph", "state", "class", "er"] {
            let Some(section) = raw.get(section) else {
                continue;
            };
            self.read_graph_section(section);
        }
        self.read_graph_section(&raw);
        if let Some(sequence) = raw.get("sequence") {
            if let Some(mirror) = sequence.get("mirrorActors").and_then(ConfigValue::as_bool) {
                self.mirror_actors = Some(mirror);
            }
            if let Some(show) = sequence
                .get("showSequenceNumbers")
                .and_then(ConfigValue::as_bool)
            {
                self.show_sequence_numbers = show;
            }
            if let Some(wrap) = sequence.get("wrap").and_then(ConfigValue::as_bool) {
                self.wrap = wrap;
            }
        }
    }

    fn read_graph_section(&mut self, section: &ConfigValue) {
        if let Some(curve) = section.get("curve").and_then(ConfigValue::as_string) {
            self.curve = match curve.as_str() {
                "linear" | "natural" | "monotoneX" | "monotoneY" => CurveStyle::Linear,
                "step" | "stepBefore" | "stepAfter" => CurveStyle::Step,
                _ => CurveStyle::Basis,
            };
        }
        if let Some(value) = section.get("nodeSpacing").and_then(ConfigValue::as_f64) {
            self.node_spacing = Some(value.clamp(1.0, 1000.0));
        }
        if let Some(value) = section.get("rankSpacing").and_then(ConfigValue::as_f64) {
            self.rank_spacing = Some(value.clamp(1.0, 1000.0));
        }
        if let Some(value) = section.get("diagramPadding").and_then(ConfigValue::as_f64) {
            self.diagram_padding = Some(value.clamp(0.0, 1000.0));
        }
    }
}

/// Parse a JSON5-ish value: JSON plus single-quoted strings, unquoted keys, trailing commas,
/// and `//` comments.
///
/// # Errors
/// Returns a message and byte offset when the text is not a value.
pub fn parse_json(text: &str) -> Result<ConfigValue, (String, usize)> {
    let mut parser = JsonParser {
        bytes: text.as_bytes(),
        text,
        pos: 0,
        depth: 0,
    };
    let value = parser.value()?;
    parser.ws();
    if parser.pos < parser.bytes.len() {
        return Err(("unexpected text after value".into(), parser.pos));
    }
    Ok(value)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    pos: usize,
    depth: usize,
}

impl JsonParser<'_> {
    fn ws(&mut self) {
        while self.pos < self.bytes.len() {
            let byte = self.bytes[self.pos];
            if byte.is_ascii_whitespace() {
                self.pos += 1;
            } else if byte == b'/' && self.bytes.get(self.pos + 1) == Some(&b'/') {
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn value(&mut self) -> Result<ConfigValue, (String, usize)> {
        self.ws();
        self.depth += 1;
        if self.depth > 64 {
            return Err(("configuration is nested too deeply".into(), self.pos));
        }
        let result = match self.bytes.get(self.pos) {
            None => Err(("expected a value".into(), self.pos)),
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"' | b'\'') => self.string().map(ConfigValue::String),
            Some(_) => Ok(self.bare()),
        };
        self.depth -= 1;
        result
    }

    fn object(&mut self) -> Result<ConfigValue, (String, usize)> {
        self.pos += 1;
        let mut map = BTreeMap::new();
        loop {
            self.ws();
            match self.bytes.get(self.pos) {
                None => return Err(("unterminated object".into(), self.pos)),
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(ConfigValue::Map(map));
                }
                Some(b',') => {
                    self.pos += 1;
                    continue;
                }
                _ => {}
            }
            let key = match self.bytes[self.pos] {
                b'"' | b'\'' => self.string()?,
                _ => {
                    let start = self.pos;
                    while self.pos < self.bytes.len()
                        && (self.bytes[self.pos].is_ascii_alphanumeric()
                            || matches!(self.bytes[self.pos], b'_' | b'-' | b'$'))
                    {
                        self.pos += 1;
                    }
                    if start == self.pos {
                        return Err(("expected a key".into(), self.pos));
                    }
                    self.text[start..self.pos].to_string()
                }
            };
            self.ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(("expected ':' after key".into(), self.pos));
            }
            self.pos += 1;
            let value = self.value()?;
            map.insert(key, value);
        }
    }

    fn array(&mut self) -> Result<ConfigValue, (String, usize)> {
        self.pos += 1;
        let mut list = Vec::new();
        loop {
            self.ws();
            match self.bytes.get(self.pos) {
                None => return Err(("unterminated list".into(), self.pos)),
                Some(b']') => {
                    self.pos += 1;
                    return Ok(ConfigValue::List(list));
                }
                Some(b',') => {
                    self.pos += 1;
                }
                _ => list.push(self.value()?),
            }
        }
    }

    fn string(&mut self) -> Result<String, (String, usize)> {
        let quote = self.bytes[self.pos];
        let start = self.pos;
        self.pos += 1;
        let mut out = String::new();
        loop {
            let Some(ch) = self.text[self.pos..].chars().next() else {
                return Err(("unterminated string".into(), start));
            };
            self.pos += ch.len_utf8();
            if ch as u32 == u32::from(quote) {
                return Ok(out);
            }
            if ch == '\\' {
                let Some(escaped) = self.text[self.pos..].chars().next() else {
                    return Err(("unterminated string".into(), start));
                };
                self.pos += escaped.len_utf8();
                out.push(match escaped {
                    'n' => '\n',
                    't' => '\t',
                    other => other,
                });
            } else {
                out.push(ch);
            }
        }
    }

    fn bare(&mut self) -> ConfigValue {
        let start = self.pos;
        while self.pos < self.bytes.len() && !matches!(self.bytes[self.pos], b',' | b'}' | b']') {
            self.pos += 1;
        }
        scalar(self.text[start..self.pos].trim())
    }
}

fn scalar(text: &str) -> ConfigValue {
    match text {
        "true" => ConfigValue::Bool(true),
        "false" => ConfigValue::Bool(false),
        "null" | "~" | "" => ConfigValue::Null,
        _ => text.parse::<f64>().map_or_else(
            |_| ConfigValue::String(unquote_scalar(text)),
            ConfigValue::Number,
        ),
    }
}

fn unquote_scalar(text: &str) -> String {
    let bytes = text.as_bytes();
    if bytes.len() >= 2
        && (bytes[0] == b'"' || bytes[0] == b'\'')
        && bytes[bytes.len() - 1] == bytes[0]
    {
        text[1..text.len() - 1].to_string()
    } else {
        text.to_string()
    }
}

/// Parse the YAML subset Mermaid front matter uses: nested block maps by indentation,
/// `key: value` scalars, `- item` lists, inline `{}` / `[]` flow values, and `#` comments.
#[must_use]
pub fn parse_yaml(text: &str) -> ConfigValue {
    let lines: Vec<(usize, &str)> = text
        .lines()
        .filter_map(|line| {
            let content = strip_yaml_comment(line);
            if content.trim().is_empty() {
                return None;
            }
            let indent = content.len() - content.trim_start().len();
            Some((indent, content.trim_end()))
        })
        .collect();
    let mut index = 0;
    yaml_block(&lines, &mut index, 0, 0)
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_quote: Option<char> = None;
    for (index, ch) in line.char_indices() {
        match (ch, in_quote) {
            ('"' | '\'', None) => in_quote = Some(ch),
            (c, Some(q)) if c == q => in_quote = None,
            ('#', None) if index == 0 || line[..index].ends_with(' ') => return &line[..index],
            _ => {}
        }
    }
    line
}

fn yaml_block(
    lines: &[(usize, &str)],
    index: &mut usize,
    indent: usize,
    depth: usize,
) -> ConfigValue {
    if depth > 32 {
        *index = lines.len();
        return ConfigValue::Null;
    }
    let Some(&(first_indent, first)) = lines.get(*index) else {
        return ConfigValue::Null;
    };
    if first_indent < indent {
        return ConfigValue::Null;
    }
    let block_indent = first_indent;
    if first.trim_start().starts_with("- ") || first.trim() == "-" {
        let mut list = Vec::new();
        while let Some(&(line_indent, line)) = lines.get(*index) {
            if line_indent != block_indent || !line.trim_start().starts_with('-') {
                break;
            }
            *index += 1;
            let item = line.trim_start()[1..].trim();
            if item.is_empty() {
                list.push(yaml_block(lines, index, block_indent + 1, depth + 1));
            } else {
                list.push(yaml_scalar(item));
            }
        }
        return ConfigValue::List(list);
    }
    let mut map = BTreeMap::new();
    while let Some(&(line_indent, line)) = lines.get(*index) {
        if line_indent != block_indent {
            if line_indent > block_indent {
                *index += 1;
                continue;
            }
            break;
        }
        *index += 1;
        let content = line.trim();
        let Some(colon) = find_key_colon(content) else {
            continue;
        };
        let key = unquote_scalar(content[..colon].trim());
        let rest = content[colon + 1..].trim();
        let value = if rest.is_empty() {
            yaml_block(lines, index, block_indent + 1, depth + 1)
        } else if rest == "|" || rest == ">" || rest == "|-" || rest == ">-" {
            let mut parts = Vec::new();
            while let Some(&(child_indent, child)) = lines.get(*index) {
                if child_indent <= block_indent {
                    break;
                }
                parts.push(child.trim());
                *index += 1;
            }
            ConfigValue::String(parts.join(if rest.starts_with('|') { "\n" } else { " " }))
        } else {
            yaml_scalar(rest)
        };
        map.insert(key, value);
    }
    ConfigValue::Map(map)
}

fn find_key_colon(content: &str) -> Option<usize> {
    let mut in_quote: Option<char> = None;
    for (index, ch) in content.char_indices() {
        match (ch, in_quote) {
            ('"' | '\'', None) if index == 0 => in_quote = Some(ch),
            (c, Some(q)) if c == q => in_quote = None,
            (':', None) => {
                let next = content[index + 1..].chars().next();
                if next.is_none() || next == Some(' ') {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

fn yaml_scalar(text: &str) -> ConfigValue {
    if (text.starts_with('{') || text.starts_with('['))
        && let Ok(value) = parse_json(text)
    {
        return value;
    }
    scalar(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json5ish() {
        let value =
            parse_json("{ 'theme': 'dark', flowchart: { curve: linear, nodeSpacing: 30, }, }")
                .unwrap();
        let mut config = Config::default();
        config.apply(value);
        assert_eq!(config.theme, ThemeName::Dark);
        assert_eq!(config.curve, CurveStyle::Linear);
        assert_eq!(config.node_spacing, Some(30.0));
    }

    #[test]
    fn yaml_front_matter() {
        let value = parse_yaml(
            "title: Hello world\nconfig:\n  theme: forest # comment\n  themeVariables:\n    primaryColor: \"#ff0000\"\n  flowchart:\n    curve: linear\n",
        );
        assert_eq!(
            value
                .get("title")
                .and_then(ConfigValue::as_string)
                .as_deref(),
            Some("Hello world")
        );
        let mut config = Config::default();
        config.apply(value.get("config").cloned().unwrap());
        assert_eq!(config.theme, ThemeName::Forest);
        assert_eq!(config.theme_variables["primaryColor"], "#ff0000");
        assert_eq!(config.curve, CurveStyle::Linear);
    }
}
