//! Label text: entity codes, markdown strings, line breaks, sanitization, and measurement.

/// A run of label text with inline formatting.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextRun {
    /// Plain text (sanitized: no control characters).
    pub text: String,
    /// Rendered bold.
    pub bold: bool,
    /// Rendered italic.
    pub italic: bool,
    /// Rendered as inline code.
    pub code: bool,
}

/// A label: lines of formatted runs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Label {
    /// Lines, each a sequence of runs.
    pub lines: Vec<Vec<TextRun>>,
}

impl Label {
    /// A single-line plain label.
    #[must_use]
    pub fn plain(text: &str) -> Self {
        let mut label = Self::default();
        for line in text.split('\n') {
            label.lines.push(vec![TextRun {
                text: sanitize(line),
                ..TextRun::default()
            }]);
        }
        label
    }

    /// Whether the label has no visible text.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lines
            .iter()
            .all(|line| line.iter().all(|run| run.text.trim().is_empty()))
    }

    /// Lines as plain strings.
    #[must_use]
    pub fn plain_lines(&self) -> Vec<String> {
        self.lines
            .iter()
            .map(|line| line.iter().map(|run| run.text.as_str()).collect())
            .collect()
    }

    /// All text joined with newlines.
    #[must_use]
    pub fn to_plain(&self) -> String {
        self.plain_lines().join("\n")
    }
}

/// Remove control characters and terminal escape sequences; tabs become spaces.
#[must_use]
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\t' => out.push(' '),
            '\u{1b}' => {
                // Skip an escape sequence: ESC [ ... final byte, or ESC + one char.
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                } else if chars.peek() == Some(&']') {
                    // OSC: until BEL or ST.
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' {
                            break;
                        }
                        if next == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                } else {
                    chars.next();
                }
            }
            c if c.is_control() => {}
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Decode Mermaid entity codes (`#quot;`, `#35;`, `#x23;`) and the common HTML entities
/// (`&amp;`, `&lt;`, `&#35;`).
#[must_use]
pub fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(['#', '&']) {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        if let Some((decoded, consumed)) = decode_one(tail) {
            out.push_str(&decoded);
            rest = &tail[consumed..];
        } else {
            out.push_str(&tail[..1]);
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

fn decode_one(tail: &str) -> Option<(String, usize)> {
    let lead = tail.as_bytes()[0];
    let body_start = if lead == b'&' && tail.as_bytes().get(1) == Some(&b'#') {
        2
    } else {
        1
    };
    let end = tail[body_start..].find(';')? + body_start;
    let name = &tail[body_start..end];
    if name.is_empty() || name.len() > 12 {
        return None;
    }
    let numeric = lead == b'#' || body_start == 2;
    let decoded = if numeric && name.chars().all(|c| c.is_ascii_digit()) {
        char::from_u32(name.parse().ok()?)?.to_string()
    } else if numeric && (name.starts_with('x') || name.starts_with('X')) {
        char::from_u32(u32::from_str_radix(&name[1..], 16).ok()?)?.to_string()
    } else if body_start == 1 {
        named_entity(name)?.to_string()
    } else {
        return None;
    };
    Some((decoded, end + 1))
}

fn named_entity(name: &str) -> Option<&'static str> {
    Some(match name {
        "quot" => "\"",
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        "semi" => ";",
        "colon" => ":",
        "num" => "#",
        "copy" => "©",
        "reg" => "®",
        "hellip" => "…",
        "mdash" => "—",
        "ndash" => "–",
        "rarr" => "→",
        "larr" => "←",
        "uarr" => "↑",
        "darr" => "↓",
        "harr" => "↔",
        "hearts" => "♥",
        "infin" => "∞",
        "deg" => "°",
        "times" => "×",
        "divide" => "÷",
        "plusmn" => "±",
        "ne" => "≠",
        "le" => "≤",
        "ge" => "≥",
        "check" => "✓",
        _ => return None,
    })
}

/// Parse a label as written in a diagram (already unquoted).
///
/// `markdown` selects Mermaid's
/// markdown-string mode (`"`text`"`), where newlines break lines and `**`/`*` format.
/// Outside markdown mode, `<br>` breaks lines and `<b>`/`<i>`/`<strong>`/`<em>` format; all
/// other HTML tags are dropped.
#[must_use]
#[allow(clippy::too_many_lines)] // A single-pass label scanner.
pub fn parse_label(raw: &str, markdown: bool) -> Label {
    let decoded = decode_entities(raw);
    let mut label = Label::default();
    let mut line: Vec<TextRun> = Vec::new();
    let mut current = TextRun::default();
    let mut bold = false;
    let mut italic = false;
    let mut code = false;
    let flush = |current: &mut TextRun, line: &mut Vec<TextRun>, b: bool, i: bool, c: bool| {
        if !current.text.is_empty() {
            line.push(std::mem::take(current));
        }
        current.bold = b;
        current.italic = i;
        current.code = c;
    };
    let chars: Vec<char> = decoded.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '<'
            && let Some((tag, len)) = html_tag(&chars[index..])
        {
            index += len;
            match tag.as_str() {
                "br" | "br/" => {
                    flush(&mut current, &mut line, bold, italic, code);
                    label.lines.push(std::mem::take(&mut line));
                }
                "b" | "strong" => {
                    flush(&mut current, &mut line, true, italic, code);
                    bold = true;
                }
                "/b" | "/strong" => {
                    flush(&mut current, &mut line, false, italic, code);
                    bold = false;
                }
                "i" | "em" => {
                    flush(&mut current, &mut line, bold, true, code);
                    italic = true;
                }
                "/i" | "/em" => {
                    flush(&mut current, &mut line, bold, false, code);
                    italic = false;
                }
                "code" => {
                    flush(&mut current, &mut line, bold, italic, true);
                    code = true;
                }
                "/code" => {
                    flush(&mut current, &mut line, bold, italic, false);
                    code = false;
                }
                _ => {}
            }
            continue;
        }
        if ch == '\n' || (ch == '\\' && chars.get(index + 1) == Some(&'n') && !markdown) {
            if ch == '\\' && !markdown {
                // Mermaid renders a literal "\n" in labels as a line break.
                index += 1;
            }
            flush(&mut current, &mut line, bold, italic, code);
            label.lines.push(std::mem::take(&mut line));
            index += 1;
            continue;
        }
        if markdown && !code {
            if ch == '*' && chars.get(index + 1) == Some(&'*') {
                bold = !bold;
                flush(&mut current, &mut line, bold, italic, code);
                index += 2;
                continue;
            }
            if ch == '*' || (ch == '_' && word_boundary(&chars, index)) {
                italic = !italic;
                flush(&mut current, &mut line, bold, italic, code);
                index += 1;
                continue;
            }
        }
        if markdown && ch == '`' {
            code = !code;
            flush(&mut current, &mut line, bold, italic, code);
            index += 1;
            continue;
        }
        current.text.push(ch);
        index += 1;
    }
    flush(&mut current, &mut line, bold, italic, code);
    label.lines.push(line);
    for line in &mut label.lines {
        for run in line.iter_mut() {
            run.text = sanitize(&run.text);
        }
        line.retain(|run| !run.text.is_empty());
        if markdown {
            trim_line(line);
        }
    }
    if label.lines.iter().all(Vec::is_empty) {
        label.lines.truncate(1);
    }
    label
}

fn trim_line(line: &mut [TextRun]) {
    if let Some(first) = line.first_mut() {
        first.text = first.text.trim_start().to_string();
    }
    if let Some(last) = line.last_mut() {
        last.text = last.text.trim_end().to_string();
    }
}

fn word_boundary(chars: &[char], index: usize) -> bool {
    let before = index.checked_sub(1).and_then(|i| chars.get(i));
    let after = chars.get(index + 1);
    !(before.is_some_and(|c| c.is_alphanumeric()) && after.is_some_and(|c| c.is_alphanumeric()))
}

fn html_tag(chars: &[char]) -> Option<(String, usize)> {
    let end = chars.iter().take(64).position(|&c| c == '>')?;
    let inner: String = chars[1..end].iter().collect();
    let inner = inner.trim();
    let name: String = inner
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '/')
        .collect::<String>()
        .to_ascii_lowercase();
    let self_closing = inner.ends_with('/');
    if name.is_empty()
        || !name
            .trim_start_matches('/')
            .starts_with(|c: char| c.is_ascii_alphabetic())
    {
        return None;
    }
    let name = if self_closing && name == "br" {
        "br/".to_string()
    } else {
        name
    };
    Some((name, end + 1))
}

/// Strip one level of surrounding double quotes and detect markdown strings (`"`…`"`).
/// Returns the inner text and whether it is a markdown string.
#[must_use]
pub fn unquote(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        if inner.len() >= 2 && inner.starts_with('`') && inner.ends_with('`') {
            return (inner[1..inner.len() - 1].to_string(), true);
        }
        return (inner.to_string(), false);
    }
    (trimmed.to_string(), false)
}

/// Parse a raw (possibly quoted) label.
#[must_use]
pub fn label_from_raw(raw: &str) -> Label {
    let (text, markdown) = unquote(raw);
    parse_label(&text, markdown)
}

/// Number of terminal cells `ch` occupies (0, 1, or 2).
#[must_use]
pub fn char_cells(ch: char) -> usize {
    let cp = u32::from(ch);
    if cp == 0 || ch.is_control() {
        return 0;
    }
    if is_zero_width(cp) {
        return 0;
    }
    if is_wide(cp) { 2 } else { 1 }
}

const fn is_zero_width(cp: u32) -> bool {
    matches!(cp,
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x0610..=0x061A
        | 0x064B..=0x065F | 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E
        | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x200B..=0x200F | 0x20D0..=0x20FF
        | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0xE0100..=0xE01EF)
}

const fn is_wide(cp: u32) -> bool {
    matches!(cp,
        0x1100..=0x115F | 0x231A..=0x231B | 0x2329..=0x232A | 0x23E9..=0x23EC | 0x23F0
        | 0x23F3 | 0x25FD..=0x25FE | 0x2614..=0x2615 | 0x2648..=0x2653 | 0x267F | 0x2693
        | 0x26A1 | 0x26AA..=0x26AB | 0x26BD..=0x26BE | 0x26C4..=0x26C5 | 0x26CE | 0x26D4
        | 0x26EA | 0x26F2..=0x26F3 | 0x26F5 | 0x26FA | 0x26FD | 0x2705 | 0x270A..=0x270B
        | 0x2728 | 0x274C | 0x274E | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27B0
        | 0x27BF | 0x2B1B..=0x2B1C | 0x2B50 | 0x2B55 | 0x2E80..=0x303E | 0x3041..=0x33FF
        | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xA000..=0xA4CF | 0xA960..=0xA97F
        | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE10..=0xFE19 | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F004 | 0x1F0CF | 0x1F18E
        | 0x1F191..=0x1F19A | 0x1F200..=0x1F251 | 0x1F300..=0x1F64F | 0x1F680..=0x1F6FF
        | 0x1F7E0..=0x1F7EB | 0x1F90C..=0x1F9FF | 0x1FA70..=0x1FAFF | 0x20000..=0x3FFFD)
}

/// Terminal cell width of a string.
#[must_use]
pub fn str_cells(text: &str) -> usize {
    text.chars().map(char_cells).sum()
}

/// Font attributes that affect measurement.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FontStyle {
    /// Font size in the measurer's units (ignored by cell measurers).
    pub size: f64,
    /// Bold text.
    pub bold: bool,
    /// Italic text.
    pub italic: bool,
}

/// Measures text for layout. Implement it to supply real font metrics.
pub trait TextMeasurer {
    /// Width of one line of text.
    fn width(&self, text: &str, font: FontStyle) -> f64;
    /// Height of one line.
    fn line_height(&self, font: FontStyle) -> f64;
}

/// Measures in terminal cells: one unit per column, one unit per row.
#[derive(Debug, Clone, Copy, Default)]
pub struct CellMeasurer;

impl TextMeasurer for CellMeasurer {
    fn width(&self, text: &str, _font: FontStyle) -> f64 {
        #[allow(clippy::cast_precision_loss)] // Cell widths are small integers.
        let width = str_cells(text) as f64;
        width
    }

    fn line_height(&self, _font: FontStyle) -> f64 {
        1.0
    }
}

/// Approximate proportional-font metrics (a sans-serif like Trebuchet MS / Arial), in pixels.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeuristicFontMeasurer;

impl TextMeasurer for HeuristicFontMeasurer {
    fn width(&self, text: &str, font: FontStyle) -> f64 {
        let size = if font.size > 0.0 { font.size } else { 16.0 };
        let em: f64 = text.chars().map(char_em).sum();
        em * size * if font.bold { 1.06 } else { 1.0 }
    }

    fn line_height(&self, font: FontStyle) -> f64 {
        let size = if font.size > 0.0 { font.size } else { 16.0 };
        size * 1.5
    }
}

/// Fixed-advance (monospace) font metrics, in pixels: every narrow character advances
/// `advance_em` ems and every wide (CJK, emoji) character twice that.
#[derive(Debug, Clone, Copy)]
pub struct MonospaceMeasurer {
    /// Advance of one narrow character, in ems (0.6 for most monospace fonts).
    pub advance_em: f64,
}

impl Default for MonospaceMeasurer {
    fn default() -> Self {
        Self { advance_em: 0.6 }
    }
}

impl TextMeasurer for MonospaceMeasurer {
    fn width(&self, text: &str, font: FontStyle) -> f64 {
        let size = if font.size > 0.0 { font.size } else { 16.0 };
        #[allow(clippy::cast_precision_loss)] // Cell widths are small integers.
        let cells = str_cells(text) as f64;
        cells * self.advance_em * size
    }

    fn line_height(&self, font: FontStyle) -> f64 {
        let size = if font.size > 0.0 { font.size } else { 16.0 };
        size * 1.5
    }
}

fn char_em(ch: char) -> f64 {
    match ch {
        'i' | 'j' | 'l' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' | '`' => 0.28,
        'f' | 't' | 'r' | 'I' | '(' | ')' | '[' | ']' | '{' | '}' | '/' | '\\' | '-' => 0.36,
        ' ' => 0.3,
        'm' | 'w' | 'M' | 'W' | '@' | '%' => 0.85,
        'A'..='Z' => 0.66,
        '0'..='9' => 0.56,
        'a'..='z' => 0.52,
        c if char_cells(c) == 2 => 1.0,
        c if char_cells(c) == 0 => 0.0,
        _ => 0.6,
    }
}

/// Measure a label: (width, height).
#[must_use]
pub fn measure_label(label: &Label, measurer: &dyn TextMeasurer, font: FontStyle) -> (f64, f64) {
    let mut width: f64 = 0.0;
    for line in &label.lines {
        let mut line_width = 0.0;
        for run in line {
            line_width += measurer.width(
                &run.text,
                FontStyle {
                    bold: run.bold || font.bold,
                    italic: run.italic || font.italic,
                    ..font
                },
            );
        }
        width = width.max(line_width);
    }
    #[allow(clippy::cast_precision_loss)] // Line counts are small.
    let lines = label.lines.len().max(1) as f64;
    (width, lines * measurer.line_height(font))
}

/// Greedily wrap a plain string to `max_cells` columns.
#[must_use]
pub fn wrap_words(text: &str, max: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && str_cells(&line) + 1 + str_cells(word) > max {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entities_decode() {
        assert_eq!(
            decode_entities("A #quot;B#quot; #35; #9829;"),
            "A \"B\" # ♥"
        );
        assert_eq!(
            decode_entities("a &amp; b &lt;c&gt; #nope"),
            "a & b <c> #nope"
        );
    }

    #[test]
    fn labels_break_and_format() {
        let label = parse_label("one<br>two <b>bold</b>", false);
        assert_eq!(label.plain_lines(), vec!["one", "two bold"]);
        assert!(label.lines[1][1].bold);
        let md = parse_label("This **is** _md_\nline", true);
        assert_eq!(md.plain_lines(), vec!["This is md", "line"]);
        assert!(md.lines[0][1].bold);
        assert!(md.lines[0][3].italic);
    }

    #[test]
    fn sanitize_strips_escapes() {
        assert_eq!(sanitize("a\u{1b}[31mred\u{1b}[0m\u{7}b"), "aredb");
        assert_eq!(sanitize("x\u{1b}]0;title\u{7}y"), "xy");
    }

    #[test]
    fn widths() {
        assert_eq!(str_cells("ab漢字"), 6);
        assert_eq!(str_cells("e\u{301}"), 1);
    }
}
