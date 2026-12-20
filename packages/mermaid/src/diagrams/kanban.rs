//! Kanban boards (`kanban`): AST, parser, and a column layout.
//!
//! Columns sit at the board's outer indentation; cards are indented beneath them. A card may
//! carry `@{ ticket: ..., assigned: ..., priority: ... }` metadata, and the
//! `kanban.ticketBaseUrl` configuration value (with `#TICKET#` substituted) turns its ticket
//! into a link.

#[cfg(feature = "layout")]
use crate::config::Config;
use crate::config::ConfigValue;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::model::{LineKind, NodeShape, Role};
#[cfg(feature = "layout")]
use crate::scene::{Anchor, Item, LineItem, NodeItem, Point, Rect, RectItem, Scene, TextItem};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::str_cells;
use crate::text::{Label, decode_entities, label_from_raw, sanitize, unquote};

/// A card's priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// `Very High`.
    VeryHigh,
    /// `High`.
    High,
    /// `Low`.
    Low,
    /// `Very Low`.
    VeryLow,
}

impl Priority {
    /// Parse a priority name (case- and space-insensitive).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let key: String = text
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
            .collect::<String>()
            .to_ascii_lowercase();
        Some(match key.as_str() {
            "veryhigh" => Self::VeryHigh,
            "high" => Self::High,
            "low" => Self::Low,
            "verylow" => Self::VeryLow,
            _ => return None,
        })
    }

    /// The name as written in Mermaid.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::VeryHigh => "Very High",
            Self::High => "High",
            Self::Low => "Low",
            Self::VeryLow => "Very Low",
        }
    }
}

/// A card in a column.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Card {
    /// Explicit id (`id[Text]`), if any.
    pub id: Option<String>,
    /// Card text.
    pub label: Label,
    /// `ticket` metadata.
    pub ticket: Option<String>,
    /// `assigned` metadata.
    pub assigned: Option<String>,
    /// `priority` metadata.
    pub priority: Option<Priority>,
    /// Source span.
    pub span: Span,
}

impl Card {
    /// The ticket link, from a base URL containing `#TICKET#`.
    #[must_use]
    pub fn ticket_url(&self, base: &str) -> Option<String> {
        let ticket = self.ticket.as_deref()?;
        base.contains("#TICKET#")
            .then(|| base.replace("#TICKET#", ticket))
    }
}

/// A column with its cards.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Column {
    /// Explicit id (`id[Title]`), if any.
    pub id: Option<String>,
    /// Column title.
    pub title: Label,
    /// Cards, top to bottom.
    pub cards: Vec<Card>,
    /// Source span.
    pub span: Span,
}

/// A parsed kanban board.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Kanban {
    /// Columns, left to right.
    pub columns: Vec<Column>,
    /// `kanban.ticketBaseUrl` (with `#TICKET#` placeholder), from the configuration.
    pub ticket_base_url: Option<String>,
}

/// One significant line with its indentation (tabs count as four columns).
struct Line<'a> {
    indent: usize,
    text: &'a str,
    span: Span,
}

fn lines(src: &str, start: usize) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    let mut offset = start;
    for raw in src.get(start..).unwrap_or("").split_inclusive('\n') {
        let line_start = offset;
        offset += raw.len();
        let text = raw.trim();
        if text.is_empty() {
            continue;
        }
        let lead = raw.len() - raw.trim_start().len();
        let indent = raw[..lead]
            .chars()
            .map(|c| if c == '\t' { 4 } else { 1 })
            .sum();
        let begin = line_start + lead;
        out.push(Line {
            indent,
            text,
            span: Span::new(begin, begin + text.len()),
        });
    }
    out
}

/// Split `id[Text]@{...}` into (id, text, metadata).
fn split_item(text: &str, span: Span) -> ParseResult<(Option<String>, Label, Option<String>)> {
    let (head, meta) = match text.find("@{") {
        Some(at) => {
            let meta = text[at + 2..].trim();
            let Some(meta) = meta.strip_suffix('}') else {
                return Err(ParseError::new(
                    Span::new(span.start + at, span.end),
                    "card metadata is not closed",
                )
                .with_help("close the metadata with `}`, as in `id[Task]@{ priority: 'High' }`"));
            };
            (text[..at].trim_end(), Some(meta.to_string()))
        }
        None => (text, None),
    };
    if let Some(open) = head.find('[') {
        let Some(inner) = head[open + 1..].strip_suffix(']') else {
            return Err(ParseError::new(span, "`[` is not closed")
                .with_help("write the text as `id[Text]`"));
        };
        let id = head[..open].trim();
        if !id
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
        {
            return Err(ParseError::new(span, format!("invalid id `{id}`"))
                .with_help("ids use letters, digits, `_` and `-`"));
        }
        let id = (!id.is_empty()).then(|| id.to_string());
        Ok((id, label_from_raw(inner.trim()), meta))
    } else {
        if head.contains(']') {
            return Err(
                ParseError::new(span, "unexpected `]`").with_help("write the text as `id[Text]`")
            );
        }
        Ok((None, label_from_raw(head.trim()), meta))
    }
}

/// Parse `key: value, key: 'value'` metadata into the card.
fn apply_metadata(card: &mut Card, meta: &str, span: Span) -> ParseResult<()> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in meta.chars() {
        match ch {
            '"' | '\'' if quote.is_none() => {
                quote = Some(ch);
                current.push(ch);
            }
            c if Some(c) == quote => {
                quote = None;
                current.push(ch);
            }
            ',' | '\n' if quote.is_none() => items.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    items.push(current);
    for item in items {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let Some((key, value)) = item.split_once(':') else {
            return Err(
                ParseError::new(span, format!("expected `key: value`, found `{item}`"))
                    .with_help("card metadata looks like `@{ ticket: MC-1, assigned: 'me' }`"),
            );
        };
        let value = value.trim();
        let value = if value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2 {
            value[1..value.len() - 1].to_string()
        } else {
            unquote(value).0
        };
        let value = sanitize(&decode_entities(&value));
        match key.trim() {
            "ticket" => card.ticket = Some(value),
            "assigned" => card.assigned = Some(value),
            "priority" => {
                card.priority = Some(Priority::parse(&value).ok_or_else(|| {
                    ParseError::new(span, format!("unknown priority `{value}`"))
                        .with_help("use 'Very High', 'High', 'Low' or 'Very Low'")
                })?);
            }
            // Other keys (`label`, `icon`, ...) are accepted and ignored.
            _ => {}
        }
    }
    Ok(())
}

/// Parse a kanban board.
///
/// # Errors
/// Returns an error for cards before the first column, unclosed brackets or metadata, and
/// unknown priorities.
pub fn parse(pre: &Preprocessed) -> ParseResult<Kanban> {
    let src = pre.body.as_str();
    let start = pre.keyword_span.end;
    let header = &src[start..src[start..].find('\n').map_or(src.len(), |i| start + i)];
    if !header.trim().is_empty() {
        return Err(ParseError::new(
            Span::new(start, start + header.len()),
            format!("unexpected `{}` after kanban", header.trim()),
        ));
    }
    let mut board = Kanban {
        ticket_base_url: pre
            .config
            .raw
            .get("kanban")
            .and_then(|k| k.get("ticketBaseUrl"))
            .and_then(ConfigValue::as_string),
        ..Kanban::default()
    };
    let all = lines(src, start + header.len());
    let mut index = 0;
    let column_indent = all.first().map_or(0, |l| l.indent);
    while index < all.len() {
        let line = &all[index];
        // Metadata may continue over several lines until its `}`.
        let mut text = line.text.to_string();
        let mut span = line.span;
        if text.contains("@{") && !text.trim_end().ends_with('}') {
            while index + 1 < all.len() && !text.trim_end().ends_with('}') {
                index += 1;
                text.push('\n');
                text.push_str(all[index].text);
                span.end = all[index].span.end;
            }
        }
        index += 1;
        let (id, label, meta) = split_item(&text, span)?;
        if line.indent <= column_indent {
            if meta.is_some() {
                return Err(ParseError::new(span, "columns cannot carry metadata")
                    .with_help("indent the line to make it a card"));
            }
            board.columns.push(Column {
                id,
                title: label,
                cards: Vec::new(),
                span,
            });
            continue;
        }
        let Some(column) = board.columns.last_mut() else {
            return Err(ParseError::new(span, "card before any column")
                .with_help("start with an unindented column such as `Todo`"));
        };
        let mut card = Card {
            id,
            label,
            span,
            ..Card::default()
        };
        if let Some(meta) = meta {
            apply_metadata(&mut card, &meta, span)?;
        }
        column.cards.push(card);
    }
    if board.columns.is_empty() {
        return Err(
            ParseError::new(pre.keyword_span, "kanban board has no columns")
                .with_help("add a column such as `Todo` with indented cards beneath it"),
        );
    }
    Ok(board)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub fn element_count(board: &Kanban) -> usize {
    board.columns.iter().map(|c| 1 + c.cards.len()).sum()
}

#[cfg(feature = "layout")]
const fn priority_color(priority: Priority) -> &'static str {
    match priority {
        Priority::VeryHigh => "#e03131",
        Priority::High => "#f08c00",
        Priority::Low => "#1c7ed6",
        Priority::VeryLow => "#74c0fc",
    }
}

#[cfg(feature = "layout")]
const fn priority_glyph(priority: Priority) -> &'static str {
    match priority {
        Priority::VeryHigh => "‼",
        Priority::High => "!",
        Priority::Low => "↓",
        Priority::VeryLow => "⇊",
    }
}

#[cfg(feature = "layout")]
/// Greedily wrap every line of a label to `max` (measured by `width`).
fn wrap(label: &Label, max: f64, width: &dyn Fn(&str) -> f64) -> Vec<String> {
    let mut out = Vec::new();
    for line in label.plain_lines() {
        let mut current = String::new();
        for word in line.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if !current.is_empty() && width(&candidate) > max {
                out.push(std::mem::take(&mut current));
                current = word.to_string();
            } else {
                current = candidate;
            }
        }
        out.push(current);
    }
    out
}

#[cfg(feature = "layout")]
/// The card's metadata line: ticket (left) and assignee (right).
fn meta_text(card: &Card) -> (Option<String>, Option<String>) {
    (card.ticket.clone(), card.assigned.clone())
}

#[cfg(feature = "layout")]
/// Lay out a kanban board.
#[must_use]
#[allow(clippy::too_many_lines)] // Columns, then cards, for two unit systems.
pub fn layout(board: &Kanban, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    let cells = metrics.is_cells();
    let width = |text: &str| metrics.text_width(text);
    let line_h = metrics.line_height();
    let (gap, pad, card_gap) = if cells {
        (2.0, 2.0, 0.0)
    } else {
        (10.0, 10.0, 8.0)
    };
    // Column width: fixed in pixels (Mermaid's 200 px sections), content-sized in cells.
    let column_w = if cells {
        let widest = board
            .columns
            .iter()
            .flat_map(|c| {
                std::iter::once(str_cells(&c.title.to_plain()) + 4).chain(c.cards.iter().map(
                    |card| {
                        let (ticket, assigned) = meta_text(card);
                        let meta = ticket.map_or(0, |t| str_cells(&t))
                            + assigned.map_or(0, |a| str_cells(&a) + 3)
                            + usize::from(card.priority.is_some()) * 2;
                        card.label
                            .plain_lines()
                            .iter()
                            .map(|l| str_cells(l))
                            .max()
                            .unwrap_or(0)
                            .max(meta)
                            .min(24)
                            + 8
                    },
                ))
            })
            .max()
            .unwrap_or(12);
        #[allow(clippy::cast_precision_loss)] // Small cell counts.
        let widest = widest.clamp(12, 34) as f64;
        widest
    } else {
        200.0
    };
    let card_w = 2.0f64.mul_add(-pad, column_w);
    let text_max = if cells { card_w - 4.0 } else { card_w - 20.0 };
    let mut items = Vec::new();
    let mut texts = Vec::new();
    let header_h = if cells {
        2.0
    } else {
        2.0f64.mul_add(pad, line_h)
    };
    let mut tallest: f64 = 0.0;
    let mut column_items: Vec<(Rect, usize)> = Vec::new();
    for (index, column) in board.columns.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)] // Column counts are small.
        let x = index as f64 * (column_w + gap);
        let title = column.title.to_plain().replace('\n', " ");
        texts.push(Item::Text(TextItem {
            pos: Point::new(
                if cells { x + 2.0 } else { x + column_w / 2.0 },
                if cells { 1.5 } else { pad + line_h / 2.0 },
            ),
            anchor: if cells { Anchor::Start } else { Anchor::Middle },
            label: Label::plain(&title),
            role: Role::Text,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        let mut y = header_h;
        for (number, card) in column.cards.iter().enumerate() {
            let text_lines = wrap(&card.label, text_max, &width);
            let (ticket, assigned) = meta_text(card);
            let has_meta = ticket.is_some() || assigned.is_some() || card.priority.is_some();
            #[allow(clippy::cast_precision_loss)] // Line counts are small.
            let text_h = text_lines.len().max(1) as f64 * line_h;
            let h = if cells {
                2.0 + text_h + if has_meta { 1.0 } else { 0.0 }
            } else {
                2.0f64.mul_add(pad, text_h) + if has_meta { line_h } else { 0.0 }
            };
            let rect = Rect::new(x + pad, y, card_w, h);
            let link = board
                .ticket_base_url
                .as_deref()
                .and_then(|base| card.ticket_url(base));
            items.push(Item::Node(NodeItem {
                id: card
                    .id
                    .clone()
                    .unwrap_or_else(|| format!("card-{index}-{number}")),
                shape: NodeShape::RoundRect,
                rect,
                label: Label::default(),
                role: Role::Node,
                link,
                ..NodeItem::default()
            }));
            let text_x = if cells { rect.x + 2.0 } else { rect.x + 12.0 };
            let first_y = if cells {
                rect.y + 1.5
            } else {
                rect.y + pad + line_h / 2.0
            };
            for (row, line) in text_lines.iter().enumerate() {
                #[allow(clippy::cast_precision_loss)] // Line counts are small.
                let row_y = (row as f64).mul_add(line_h, first_y);
                texts.push(Item::Text(TextItem {
                    pos: Point::new(text_x, row_y),
                    anchor: Anchor::Start,
                    label: Label::plain(line),
                    role: Role::Node,
                    scale: 1.0,
                    ..TextItem::default()
                }));
            }
            if has_meta {
                let meta_y = text_h + first_y;
                let scale = if cells { 1.0 } else { 0.8 };
                let mut meta_x = text_x;
                if let Some(priority) = card.priority {
                    if cells {
                        texts.push(Item::Text(TextItem {
                            pos: Point::new(meta_x, meta_y),
                            anchor: Anchor::Start,
                            label: Label::plain(priority_glyph(priority)),
                            role: Role::Highlight,
                            style: Style::parse(&format!("color:{}", priority_color(priority))),
                            scale,
                            bold: true,
                            ..TextItem::default()
                        }));
                        meta_x += 2.0;
                    } else {
                        // Mermaid's coloured stripe down the card's left edge.
                        items.push(Item::Line(LineItem {
                            from: Point::new(rect.x + 3.0, rect.y + 4.0),
                            to: Point::new(rect.x + 3.0, rect.bottom() - 4.0),
                            line: LineKind::Thick,
                            role: Role::Highlight,
                            style: Style::parse(&format!(
                                "stroke:{},stroke-width:4px",
                                priority_color(priority)
                            )),
                        }));
                    }
                }
                if let Some(ticket) = ticket {
                    texts.push(Item::Text(TextItem {
                        pos: Point::new(meta_x, meta_y),
                        anchor: Anchor::Start,
                        label: Label::plain(&ticket),
                        role: Role::MutedText,
                        scale,
                        ..TextItem::default()
                    }));
                }
                if let Some(assigned) = assigned {
                    let right = if cells {
                        rect.right() - 2.0
                    } else {
                        rect.right() - 10.0
                    };
                    let label = if cells {
                        format!("@{assigned}")
                    } else {
                        assigned
                    };
                    texts.push(Item::Text(TextItem {
                        pos: Point::new(right, meta_y),
                        anchor: Anchor::End,
                        label: Label::plain(&label),
                        role: Role::MutedText,
                        scale,
                        ..TextItem::default()
                    }));
                }
            }
            y += h + card_gap;
        }
        let bottom = if cells { y + 1.0 } else { y - card_gap + pad };
        tallest = tallest.max(bottom);
        column_items.push((Rect::new(x, 0.0, column_w, 0.0), index));
    }
    if board.columns.iter().all(|c| c.cards.is_empty()) {
        tallest = tallest.max(header_h + if cells { 1.0 } else { pad });
    }
    let mut backgrounds = Vec::new();
    for (rect, index) in column_items {
        backgrounds.push(Item::Rect(RectItem {
            rect: Rect::new(rect.x, 0.0, column_w, tallest),
            radius: 5.0,
            role: Role::SeriesBackground(u8::try_from(index % 12).unwrap_or(0)),
            outline_only: false,
            ..RectItem::default()
        }));
    }
    backgrounds.extend(items);
    backgrounds.extend(texts);
    let total_w = {
        #[allow(clippy::cast_precision_loss)] // Column counts are small.
        let n = board.columns.len() as f64;
        n.mul_add(column_w + gap, -gap).max(0.0)
    };
    let pad_outer = metrics.diagram_pad;
    let mut scene = Scene {
        width: total_w,
        height: tallest,
        units: metrics.units,
        items: backgrounds,
        ..Scene::default()
    };
    scene.translate(pad_outer, pad_outer);
    scene.width = 2.0f64.mul_add(pad_outer, scene.width) + if cells { 1.0 } else { 0.0 };
    scene.height = 2.0f64.mul_add(pad_outer, scene.height);
    scene
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn board(source: &str) -> Kanban {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    #[test]
    fn columns_cards_and_metadata() {
        let b = board(
            "kanban\n  Todo\n    [Create Documentation]\n    docs[Create Blog]\n  id9[Ready]\n    id4[Parsing tests]@{ ticket: MC-2038, assigned: 'K.Sveidqvist', priority: 'High' }\n    id66[last]@{ priority: 'Very Low', assigned: 'knsv' }",
        );
        assert_eq!(b.columns.len(), 2);
        assert_eq!(b.columns[0].title.to_plain(), "Todo");
        assert_eq!(b.columns[0].id, None);
        assert_eq!(b.columns[0].cards[1].id.as_deref(), Some("docs"));
        let card = &b.columns[1].cards[0];
        assert_eq!(b.columns[1].id.as_deref(), Some("id9"));
        assert_eq!(card.ticket.as_deref(), Some("MC-2038"));
        assert_eq!(card.assigned.as_deref(), Some("K.Sveidqvist"));
        assert_eq!(card.priority, Some(Priority::High));
        assert_eq!(b.columns[1].cards[1].priority, Some(Priority::VeryLow));
        assert_eq!(element_count(&b), 6);
    }

    #[test]
    fn multiline_metadata_and_ticket_links() {
        let b = board(
            "---\nconfig:\n  kanban:\n    ticketBaseUrl: 'https://x.io/browse/#TICKET#'\n---\nkanban\n  Todo\n    a[Task]@{\n      ticket: T-1\n    }",
        );
        let card = &b.columns[0].cards[0];
        assert_eq!(card.ticket.as_deref(), Some("T-1"));
        assert_eq!(
            card.ticket_url(b.ticket_base_url.as_deref().unwrap())
                .as_deref(),
            Some("https://x.io/browse/T-1")
        );
    }

    #[test]
    fn errors() {
        let error = |s: &str| parse(&preprocess(s).unwrap()).unwrap_err().message;
        assert!(error("kanban\n").contains("no columns"));
        assert!(error("kanban\n  Todo\n    a[x]@{ priority: 'Urgent' }").contains("priority"));
        assert!(error("kanban\n  Todo\n    a[x").contains("not closed"));
        assert!(error("kanban\n  Todo\n    a[x]@{ ticket: 1").contains("not closed"));
    }
}
