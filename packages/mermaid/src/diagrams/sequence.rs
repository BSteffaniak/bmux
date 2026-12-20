//! Sequence diagrams (`sequenceDiagram`): AST, parser, and a linear layout.
//!
//! Participants are columns laid out left to right (spaced to fit message and note text);
//! events advance down the page. Activations, notes, frames (`loop` / `alt` / `opt` / `par`
//! / `critical` / `break` / `rect`), participant boxes, creation and destruction, and
//! autonumbering are all supported in both pixel and cell layouts.

use std::collections::BTreeMap;

#[cfg(feature = "layout")]
use crate::config::{Config, CurveStyle};
use crate::config::{ConfigValue, parse_json};
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
use crate::model::{LineKind, Marker};
#[cfg(feature = "layout")]
use crate::model::{NodeShape, Role};
use crate::parse_util::{after_keyword_line, lines_from};
#[cfg(feature = "layout")]
use crate::scene::{
    Anchor, CircleItem, EdgeItem, Item, LineItem, NodeItem, Point, PolygonItem, Rect, RectItem,
    Scene, TextItem,
};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::wrap_words;
use crate::text::{Label, decode_entities, label_from_raw, parse_label, sanitize};

/// Participant variants (`participant`, `actor`, and the v11 `@{ "type": ... }` types).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ParticipantKind {
    /// A box.
    #[default]
    Participant,
    /// A stick figure.
    Actor,
    /// `boundary`.
    Boundary,
    /// `control`.
    Control,
    /// `entity`.
    Entity,
    /// `database`.
    Database,
    /// `collections`.
    Collections,
    /// `queue`.
    Queue,
}

impl ParticipantKind {
    fn parse(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "participant" => Self::Participant,
            "actor" => Self::Actor,
            "boundary" => Self::Boundary,
            "control" => Self::Control,
            "entity" => Self::Entity,
            "database" => Self::Database,
            "collections" => Self::Collections,
            "queue" => Self::Queue,
            _ => return None,
        })
    }
}

/// A participant.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Participant {
    /// Id used in messages.
    pub id: String,
    /// Displayed label (`as` alias, or the id).
    pub label: Label,
    /// Variant.
    pub kind: ParticipantKind,
    /// Declared with `participant` / `actor` (rather than implied by a message).
    pub explicit: bool,
    /// `link` / `links` entries (label, url); parsed, never followed.
    pub links: Vec<(String, String)>,
    /// Enclosing `box`.
    pub group: Option<usize>,
    /// First mention.
    pub span: Span,
}

/// A `box` grouping participants.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParticipantBox {
    /// Title.
    pub label: Label,
    /// Fill colour.
    pub color: Option<String>,
    /// Member participant indices.
    pub members: Vec<usize>,
    /// Header span.
    pub span: Span,
}

/// A message arrow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Arrow {
    /// Solid or dotted.
    pub line: LineKind,
    /// Head at the sender (bidirectional arrows).
    pub start: Marker,
    /// Head at the receiver.
    pub end: Marker,
}

/// A message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Message {
    /// Sender.
    pub from: usize,
    /// Receiver.
    pub to: usize,
    /// Arrow.
    pub arrow: Arrow,
    /// Text.
    pub text: Label,
    /// `+`: activate the receiver.
    pub activate: bool,
    /// `-`: deactivate the sender.
    pub deactivate: bool,
    /// Source span.
    pub span: Span,
}

/// Where a note sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NotePlacement {
    /// `left of`.
    LeftOf,
    /// `right of`.
    #[default]
    RightOf,
    /// `over`.
    Over,
}

/// A note.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Note {
    /// Placement.
    pub placement: NotePlacement,
    /// One or two participants.
    pub participants: Vec<usize>,
    /// Text.
    pub text: Label,
    /// Source span.
    pub span: Span,
}

/// Frame kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlockKind {
    /// `loop`.
    #[default]
    Loop,
    /// `alt`.
    Alt,
    /// `opt`.
    Opt,
    /// `par`.
    Par,
    /// `critical`.
    Critical,
    /// `break`.
    Break,
    /// `rect` (background highlight).
    Rect,
}

impl BlockKind {
    const fn keyword(self) -> &'static str {
        match self {
            Self::Loop => "loop",
            Self::Alt => "alt",
            Self::Opt => "opt",
            Self::Par => "par",
            Self::Critical => "critical",
            Self::Break => "break",
            Self::Rect => "rect",
        }
    }
}

/// Branch separators inside frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchKind {
    /// `else` in `alt`.
    Else,
    /// `and` in `par`.
    And,
    /// `option` in `critical`.
    Option,
}

/// One event, in source order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A message.
    Message(Message),
    /// A note.
    Note(Note),
    /// `activate X`.
    Activate(usize),
    /// `deactivate X`.
    Deactivate(usize),
    /// Start of a frame.
    BlockStart {
        /// Kind.
        kind: BlockKind,
        /// Condition / title text.
        label: Label,
        /// `rect` colour.
        color: Option<String>,
        /// Source span.
        span: Span,
    },
    /// `else` / `and` / `option`.
    Branch {
        /// Kind.
        kind: BranchKind,
        /// Condition text.
        label: Label,
    },
    /// `end` of a frame.
    BlockEnd,
    /// `create participant X`: X appears at its next message.
    Create(usize),
    /// `destroy X`: X ends at its next message.
    Destroy(usize),
    /// `autonumber [start [step]]` / `autonumber off`.
    Autonumber {
        /// Numbering on.
        on: bool,
        /// First number.
        start: Option<u64>,
        /// Increment.
        step: Option<u64>,
    },
}

/// A parsed sequence diagram.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SequenceDiagram {
    /// `title` statement.
    pub title: Option<String>,
    /// Participants in display order.
    pub participants: Vec<Participant>,
    /// `box` groups.
    pub boxes: Vec<ParticipantBox>,
    /// Events.
    pub events: Vec<Event>,
}

impl SequenceDiagram {
    /// A participant index by id.
    #[must_use]
    pub fn participant(&self, id: &str) -> Option<usize> {
        self.participants.iter().position(|p| p.id == id)
    }
}

const ARROWS: &[(&str, LineKind, Marker, Marker)] = &[
    ("<<-->>", LineKind::Dotted, Marker::Arrow, Marker::Arrow),
    ("<<->>", LineKind::Solid, Marker::Arrow, Marker::Arrow),
    ("-->>", LineKind::Dotted, Marker::None, Marker::Arrow),
    (
        "--|\\",
        LineKind::Dotted,
        Marker::None,
        Marker::HalfArrowTop,
    ),
    (
        "--|/",
        LineKind::Dotted,
        Marker::None,
        Marker::HalfArrowBottom,
    ),
    ("-->", LineKind::Dotted, Marker::None, Marker::None),
    ("--x", LineKind::Dotted, Marker::None, Marker::Cross),
    ("--)", LineKind::Dotted, Marker::None, Marker::OpenArrow),
    ("->>", LineKind::Solid, Marker::None, Marker::Arrow),
    ("-|\\", LineKind::Solid, Marker::None, Marker::HalfArrowTop),
    (
        "-|/",
        LineKind::Solid,
        Marker::None,
        Marker::HalfArrowBottom,
    ),
    ("->", LineKind::Solid, Marker::None, Marker::None),
    ("-x", LineKind::Solid, Marker::None, Marker::Cross),
    ("-)", LineKind::Solid, Marker::None, Marker::OpenArrow),
];

/// Split a line into statements at `;`, leaving entity codes (`#59;`, `&amp;`) intact.
fn split_statements(line: &str) -> Vec<(usize, &str)> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'#' | b'&' => {
                let mut j = i + 1;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric()) && j - i < 12 {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b';' && j > i + 1 {
                    i = j + 1;
                    continue;
                }
            }
            b';' => {
                out.push((start, &line[start..i]));
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push((start, &line[start..]));
    out
}

struct Parser {
    diagram: SequenceDiagram,
    index: BTreeMap<String, usize>,
    open_box: Option<usize>,
    blocks: Vec<(BlockKind, Span)>,
    active: Vec<usize>,
}

/// Parse a sequence diagram.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<SequenceDiagram> {
    let src = pre.body.as_str();
    let start = after_keyword_line(src, pre.keyword_span.end);
    let tail = src[pre.keyword_span.end..start].trim();
    if !tail.is_empty() && tail != ";" {
        let at = pre.keyword_span.end + src[pre.keyword_span.end..].find(tail).unwrap_or(0);
        return Err(ParseError::new(
            Span::new(at, at + tail.len()),
            "unexpected text after `sequenceDiagram`",
        )
        .with_help("put statements on the following lines"));
    }
    let mut parser = Parser {
        diagram: SequenceDiagram::default(),
        index: BTreeMap::new(),
        open_box: None,
        blocks: Vec::new(),
        active: Vec::new(),
    };
    for (span, line) in lines_from(src, start) {
        for (offset, statement) in split_statements(line) {
            let trimmed = statement.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lead = statement.len() - statement.trim_start().len();
            let begin = span.start + offset + lead;
            parser.statement(trimmed, Span::new(begin, begin + trimmed.len()))?;
        }
    }
    if let Some((kind, span)) = parser.blocks.last() {
        return Err(
            ParseError::new(*span, format!("`{}` block is not closed", kind.keyword()))
                .with_help("add `end` after the block's statements"),
        );
    }
    if let Some(open) = parser.open_box {
        return Err(
            ParseError::new(parser.diagram.boxes[open].span, "`box` is not closed")
                .with_help("add `end` after the box's participants"),
        );
    }
    Ok(parser.diagram)
}

fn first_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    (&text[..end], text[end..].trim_start())
}

impl Parser {
    fn participant_index(&mut self, id: &str, span: Span) -> usize {
        if let Some(&index) = self.index.get(id) {
            return index;
        }
        self.diagram.participants.push(Participant {
            id: id.to_string(),
            label: Label::plain(&decode_entities(id)),
            span,
            ..Participant::default()
        });
        let index = self.diagram.participants.len() - 1;
        self.index.insert(id.to_string(), index);
        index
    }

    fn existing(&mut self, id: &str, span: Span) -> ParseResult<usize> {
        let id = id.trim();
        if id.is_empty() {
            return Err(ParseError::new(span, "expected a participant name"));
        }
        Ok(self.participant_index(id, span))
    }

    #[allow(clippy::too_many_lines)] // One arm per statement keyword.
    fn statement(&mut self, text: &str, span: Span) -> ParseResult<()> {
        let (word, rest) = first_word(text);
        let lower = word.to_ascii_lowercase();
        match lower.as_str() {
            "participant" | "actor" => return self.declare(word, rest, span, false),
            "create" => {
                let (kind, rest) = first_word(rest);
                if !matches!(kind, "participant" | "actor") {
                    return Err(ParseError::new(
                        span,
                        "expected `create participant <name>` or `create actor <name>`",
                    ));
                }
                return self.declare(kind, rest, span, true);
            }
            "destroy" => {
                let index = self.existing(rest, span)?;
                self.diagram.events.push(Event::Destroy(index));
                return Ok(());
            }
            "box" => {
                if self.open_box.is_some() {
                    return Err(ParseError::new(span, "boxes cannot be nested"));
                }
                if !self.blocks.is_empty() {
                    return Err(ParseError::new(span, "`box` must be at the top level"));
                }
                let (color, label) = split_color(rest);
                self.diagram.boxes.push(ParticipantBox {
                    label: label_from_raw(label),
                    color,
                    members: Vec::new(),
                    span,
                });
                self.open_box = Some(self.diagram.boxes.len() - 1);
                return Ok(());
            }
            "end" if rest.is_empty() => {
                if self.blocks.pop().is_some() {
                    self.diagram.events.push(Event::BlockEnd);
                } else if self.open_box.take().is_none() {
                    return Err(ParseError::new(span, "`end` without an open block or box"));
                }
                return Ok(());
            }
            "loop" | "alt" | "opt" | "par" | "critical" | "break" | "rect" => {
                let kind = match lower.as_str() {
                    "loop" => BlockKind::Loop,
                    "alt" => BlockKind::Alt,
                    "opt" => BlockKind::Opt,
                    "par" | "par_over" => BlockKind::Par,
                    "critical" => BlockKind::Critical,
                    "break" => BlockKind::Break,
                    _ => BlockKind::Rect,
                };
                let (color, label) = if kind == BlockKind::Rect {
                    let color = rest.trim();
                    if color.is_empty() {
                        return Err(ParseError::new(span, "`rect` needs a colour")
                            .with_help("for example `rect rgb(191, 223, 255)`"));
                    }
                    (Some(color.to_string()), Label::default())
                } else {
                    (None, parse_label(rest, false))
                };
                self.blocks.push((kind, span));
                self.diagram.events.push(Event::BlockStart {
                    kind,
                    label,
                    color,
                    span,
                });
                return Ok(());
            }
            "else" | "and" | "option" => {
                let (kind, parent) = match lower.as_str() {
                    "else" => (BranchKind::Else, BlockKind::Alt),
                    "and" => (BranchKind::And, BlockKind::Par),
                    _ => (BranchKind::Option, BlockKind::Critical),
                };
                if self.blocks.last().map(|(k, _)| *k) != Some(parent) {
                    return Err(ParseError::new(
                        Span::new(span.start, span.start + word.len()),
                        format!("`{lower}` outside an `{}` block", parent.keyword()),
                    ));
                }
                self.diagram.events.push(Event::Branch {
                    kind,
                    label: parse_label(rest, false),
                });
                return Ok(());
            }
            "note" => return self.note(rest, span),
            "activate" | "deactivate" => {
                let index = self.existing(rest, span)?;
                if lower == "activate" {
                    self.active.push(index);
                    self.diagram.events.push(Event::Activate(index));
                } else {
                    self.deactivate(index, span)?;
                    self.diagram.events.push(Event::Deactivate(index));
                }
                return Ok(());
            }
            "autonumber" => {
                let parts: Vec<&str> = rest.split_whitespace().collect();
                if parts.first() == Some(&"off") {
                    self.diagram.events.push(Event::Autonumber {
                        on: false,
                        start: None,
                        step: None,
                    });
                    return Ok(());
                }
                let number = |s: Option<&&str>| -> ParseResult<Option<u64>> {
                    s.map(|s| {
                        s.parse::<u64>().map_err(|_| {
                            ParseError::new(
                                span,
                                format!("autonumber expects numbers, found `{s}`"),
                            )
                        })
                    })
                    .transpose()
                };
                let start = number(parts.first())?;
                let step = number(parts.get(1))?;
                self.diagram.events.push(Event::Autonumber {
                    on: true,
                    start,
                    step,
                });
                return Ok(());
            }
            "title" => {
                let title = rest.trim_start_matches(':').trim();
                self.diagram.title = Some(sanitize(&decode_entities(title)));
                return Ok(());
            }
            "link" | "links" => {
                let Some((who, value)) = rest.split_once(':') else {
                    return Err(ParseError::new(
                        span,
                        format!("expected `{lower} <participant>: ...`"),
                    ));
                };
                let index = self.existing(who, span)?;
                let value = value.trim();
                if lower == "link" {
                    let (label, url) = value.split_once('@').unwrap_or((value, ""));
                    self.diagram.participants[index]
                        .links
                        .push((label.trim().to_string(), url.trim().to_string()));
                } else if let Ok(ConfigValue::Map(map)) = parse_json(value) {
                    for (label, url) in map {
                        self.diagram.participants[index]
                            .links
                            .push((label, url.as_string().unwrap_or_default()));
                    }
                } else {
                    return Err(
                        ParseError::new(span, "`links` expects a JSON object").with_help(
                            r#"for example `links Alice: {"Dashboard": "https://example.com"}`"#,
                        ),
                    );
                }
                return Ok(());
            }
            "properties" | "details" => return Ok(()),
            _ => {}
        }
        self.message(text, span)
    }

    fn deactivate(&mut self, index: usize, span: Span) -> ParseResult<()> {
        if let Some(position) = self.active.iter().rposition(|&a| a == index) {
            self.active.remove(position);
            Ok(())
        } else {
            Err(ParseError::new(
                span,
                format!("`{}` is not active", self.diagram.participants[index].id),
            )
            .with_help("deactivate only participants activated with `activate` or `+`"))
        }
    }

    fn declare(&mut self, keyword: &str, rest: &str, span: Span, create: bool) -> ParseResult<()> {
        let mut kind = if keyword.eq_ignore_ascii_case("actor") {
            ParticipantKind::Actor
        } else {
            ParticipantKind::Participant
        };
        let mut rest = rest.trim();
        let mut alias: Option<String> = None;
        // `Name@{ "type": "database", "alias": "..." }`
        if let Some(at) = rest.find("@{") {
            let meta = rest[at + 1..].trim();
            let value = parse_json(meta).map_err(|(message, _)| {
                ParseError::new(span, format!("invalid participant metadata: {message}"))
            })?;
            if let Some(name) = value.get("type").and_then(ConfigValue::as_string) {
                kind = ParticipantKind::parse(&name).ok_or_else(|| {
                    ParseError::new(span, format!("unknown participant type `{name}`"))
                        .with_help("use participant, actor, boundary, control, entity, database, collections or queue")
                })?;
            }
            alias = value.get("alias").and_then(ConfigValue::as_string);
            rest = rest[..at].trim();
        }
        let (id, label) = match find_as(rest) {
            Some((id, label)) => (id.trim(), Some(label.trim())),
            None => (rest, None),
        };
        if id.is_empty() {
            return Err(ParseError::new(
                span,
                format!("expected a name after `{keyword}`"),
            ));
        }
        if id.contains(['-', '>', ':', ',']) {
            return Err(ParseError::new(
                span,
                format!("participant name `{id}` contains a reserved character"),
            )
            .with_help("use `participant A as Some-Label` for labels with - > : or ,"));
        }
        let existed = self.index.contains_key(id);
        let index = self.participant_index(id, span);
        let participant = &mut self.diagram.participants[index];
        if existed && participant.explicit && !create {
            // Re-declaration only updates the label.
        }
        participant.explicit = true;
        participant.kind = kind;
        if let Some(label) = label.map(str::to_string).or(alias) {
            participant.label = label_from_raw(&label);
        }
        if let Some(open) = self.open_box {
            participant.group = Some(open);
            if !self.diagram.boxes[open].members.contains(&index) {
                self.diagram.boxes[open].members.push(index);
            }
        }
        if create {
            self.diagram.events.push(Event::Create(index));
        }
        Ok(())
    }

    fn note(&mut self, rest: &str, span: Span) -> ParseResult<()> {
        let lower = rest.to_ascii_lowercase();
        let (placement, after) = if lower.starts_with("left of") {
            (NotePlacement::LeftOf, &rest[7..])
        } else if lower.starts_with("right of") {
            (NotePlacement::RightOf, &rest[8..])
        } else if lower.starts_with("over") {
            (NotePlacement::Over, &rest[4..])
        } else {
            return Err(ParseError::new(
                span,
                "expected `Note left of`, `Note right of` or `Note over`",
            ));
        };
        let Some((who, text)) = after.split_once(':') else {
            return Err(ParseError::new(span, "note text is missing")
                .with_help("write `Note right of A: text`"));
        };
        let mut participants = Vec::new();
        for name in who.split(',') {
            participants.push(self.existing(name, span)?);
        }
        if participants.len() > 2 || (participants.len() == 2 && placement != NotePlacement::Over) {
            return Err(ParseError::new(
                span,
                "only `Note over` can span two participants",
            ));
        }
        self.diagram.events.push(Event::Note(Note {
            placement,
            participants,
            text: parse_label(text.trim(), false),
            span,
        }));
        Ok(())
    }

    fn message(&mut self, text: &str, span: Span) -> ParseResult<()> {
        let (head, body) = text.find(':').map_or((text, None), |colon| {
            (&text[..colon], Some(&text[colon + 1..]))
        });
        let Some((at, (token, line, start, end))) = head.char_indices().find_map(|(i, _)| {
            ARROWS
                .iter()
                .find(|(token, ..)| head[i..].starts_with(token))
                .map(|a| (i, *a))
        }) else {
            return Err(ParseError::new(span, format!("unexpected `{}`", first_word(text).0))
                .with_help("messages look like `Alice->>Bob: Hello`; see also participant, Note, loop, alt, opt, par"));
        };
        let from_name = head[..at].trim();
        let mut target = head[at + token.len()..].trim_start();
        let mut activate = false;
        let mut deactivate = false;
        if let Some(stripped) = target.strip_prefix('+') {
            activate = true;
            target = stripped;
        } else if let Some(stripped) = target.strip_prefix('-') {
            deactivate = true;
            target = stripped;
        }
        let to_name = target.trim();
        let token_span = Span::new(span.start + at, span.start + at + token.len());
        if from_name.is_empty() {
            return Err(ParseError::new(token_span, "message has no sender")
                .with_help("write `Alice->>Bob: text`"));
        }
        if to_name.is_empty() {
            return Err(ParseError::new(token_span, "message has no receiver")
                .with_help("write `Alice->>Bob: text`"));
        }
        let from = self.existing(from_name, span)?;
        let to = self.existing(to_name, span)?;
        if deactivate {
            self.deactivate(from, span)?;
        }
        if activate {
            self.active.push(to);
        }
        let raw = body.unwrap_or("").trim();
        let raw = raw
            .strip_prefix("wrap:")
            .or_else(|| raw.strip_prefix("nowrap:"))
            .unwrap_or(raw)
            .trim();
        self.diagram.events.push(Event::Message(Message {
            from,
            to,
            arrow: Arrow { line, start, end },
            text: parse_label(raw, false),
            activate,
            deactivate,
            span,
        }));
        Ok(())
    }
}

/// Find ` as ` separating an id from its alias.
fn find_as(text: &str) -> Option<(&str, &str)> {
    let lower = text.to_ascii_lowercase();
    lower.find(" as ").map(|i| (&text[..i], &text[i + 4..]))
}

/// Split an optional leading colour from a box / rect header.
fn split_color(text: &str) -> (Option<String>, &str) {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    if (lower.starts_with("rgb") || lower.starts_with("hsl"))
        && let Some(close) = text.find(')')
    {
        return (Some(text[..=close].to_string()), text[close + 1..].trim());
    }
    let (word, rest) = first_word(text);
    if word.eq_ignore_ascii_case("transparent")
        || (crate::style::Rgb::parse(word).is_some() && !rest.is_empty())
        || (crate::style::Rgb::parse(word).is_some() && word.starts_with('#'))
    {
        return (Some(word.to_string()), rest);
    }
    (None, text)
}

#[cfg(feature = "layout")]
/// Spacing constants for one unit system.
struct Spacing {
    actor_h: f64,
    actor_min_w: f64,
    actor_pad: f64,
    actor_gap: f64,
    top_gap: f64,
    label_gap: f64,
    msg_after: f64,
    msg_margin: f64,
    self_w: f64,
    self_h: f64,
    note_pad: f64,
    note_gap: f64,
    note_offset: f64,
    frame_pad: f64,
    frame_label_h: f64,
    frame_after: f64,
    activation_w: f64,
    box_pad: f64,
}

#[cfg(feature = "layout")]
impl Spacing {
    fn new(metrics: &Metrics<'_>) -> Self {
        if metrics.is_cells() {
            Self {
                actor_h: 3.0,
                actor_min_w: 0.0,
                actor_pad: 1.0,
                actor_gap: 3.0,
                top_gap: 1.0,
                label_gap: 0.0,
                msg_after: 1.0,
                msg_margin: 4.0,
                self_w: 3.0,
                self_h: 1.0,
                note_pad: 0.0,
                note_gap: 1.0,
                note_offset: 2.0,
                frame_pad: 2.0,
                frame_label_h: 1.0,
                frame_after: 1.0,
                activation_w: 2.0,
                box_pad: 2.0,
            }
        } else {
            Self {
                actor_h: 65.0,
                actor_min_w: 150.0,
                actor_pad: 15.0,
                actor_gap: 50.0,
                top_gap: 24.0,
                label_gap: 4.0,
                msg_after: 22.0,
                msg_margin: 30.0,
                self_w: 40.0,
                self_h: 24.0,
                note_pad: 10.0,
                note_gap: 12.0,
                note_offset: 12.0,
                frame_pad: 14.0,
                frame_label_h: 28.0,
                frame_after: 12.0,
                activation_w: 10.0,
                box_pad: 12.0,
            }
        }
    }
}

#[cfg(feature = "layout")]
struct Frame {
    kind: BlockKind,
    label: Label,
    color: Option<String>,
    top: f64,
    branches: Vec<(f64, BranchKind, Label)>,
    min_x: f64,
    max_x: f64,
}

#[cfg(feature = "layout")]
struct Layout<'m> {
    metrics: &'m Metrics<'m>,
    cells: bool,
    backgrounds: Vec<Item>,
    lines: Vec<Item>,
    frames: Vec<Item>,
    front: Vec<Item>,
    min_x: f64,
    max_x: f64,
    open: Vec<Frame>,
}

#[cfg(feature = "layout")]
impl Layout<'_> {
    fn extend_x(&mut self, lo: f64, hi: f64) {
        self.min_x = self.min_x.min(lo);
        self.max_x = self.max_x.max(hi);
        for frame in &mut self.open {
            frame.min_x = frame.min_x.min(lo);
            frame.max_x = frame.max_x.max(hi);
        }
    }

    fn text(&mut self, pos: Point, anchor: Anchor, label: Label, role: Role) {
        self.front.push(Item::Text(TextItem {
            pos,
            anchor,
            label,
            role,
            scale: 1.0,
            ..TextItem::default()
        }));
    }
}

#[cfg(feature = "layout")]
fn wrap_label(label: &Label, config: &Config, metrics: &Metrics<'_>) -> Label {
    if !config.wrap {
        return label.clone();
    }
    let max = if metrics.is_cells() { 30 } else { 32 };
    let mut out = Label::default();
    for line in label.plain_lines() {
        for wrapped in wrap_words(&line, max) {
            out.lines.push(Label::plain(&wrapped).lines.remove(0));
        }
    }
    out
}

#[cfg(feature = "layout")]
/// Lay out a sequence diagram.
#[must_use]
#[allow(clippy::too_many_lines)] // Columns, then events top to bottom, then assembly.
pub fn layout(diagram: &SequenceDiagram, config: &Config, metrics: &Metrics<'_>) -> Scene {
    let cells = metrics.is_cells();
    let space = Spacing::new(metrics);
    let count = diagram.participants.len();
    let snap = |v: f64| if cells { v.round() } else { v };

    // Columns.
    let widths: Vec<f64> = diagram
        .participants
        .iter()
        .map(|p| {
            let (w, _) = metrics.label_size(&p.label);
            let mut w = 2.0f64
                .mul_add(metrics.border, 2.0f64.mul_add(space.actor_pad, w))
                .max(space.actor_min_w);
            if cells && w.rem_euclid(2.0) < 0.5 {
                w += 1.0;
            }
            w
        })
        .collect();
    let mut constraints: Vec<(usize, usize, f64)> = Vec::new();
    for i in 1..count {
        let mut gap = f64::midpoint(widths[i - 1], widths[i]) + space.actor_gap;
        if diagram.participants[i - 1].group != diagram.participants[i].group {
            gap = 2.0f64.mul_add(space.box_pad, gap);
        }
        constraints.push((i - 1, i, gap));
    }
    let mut right_overhang = vec![0.0f64; count];
    let mut left_overhang = vec![0.0f64; count];
    let mut numbering = config.show_sequence_numbers;
    for event in &diagram.events {
        match event {
            Event::Autonumber { on, .. } => numbering = *on,
            Event::Message(m) => {
                let label = wrap_label(&m.text, config, metrics);
                let (mut w, _) = metrics.label_size(&label);
                if numbering && cells {
                    w += 4.0;
                }
                if m.from == m.to {
                    let need = space.self_w + w + space.msg_margin / 2.0;
                    if m.from + 1 < count {
                        constraints.push((m.from, m.from + 1, need + widths[m.from + 1] / 2.0));
                    } else {
                        right_overhang[m.from] = right_overhang[m.from].max(need);
                    }
                } else {
                    let (a, b) = (m.from.min(m.to), m.from.max(m.to));
                    constraints.push((a, b, w + space.msg_margin));
                }
            }
            Event::Note(note) => {
                let (w, _) = metrics.label_size(&wrap_label(&note.text, config, metrics));
                let note_w = 2.0f64.mul_add(metrics.border, 2.0f64.mul_add(space.note_pad, w))
                    + metrics.pick(10.0, 2.0);
                let first = note.participants[0];
                match note.placement {
                    NotePlacement::RightOf => {
                        if first + 1 < count {
                            constraints.push((
                                first,
                                first + 1,
                                space.note_offset.mul_add(2.0, note_w) + widths[first + 1] / 2.0,
                            ));
                        } else {
                            right_overhang[first] =
                                right_overhang[first].max(note_w + space.note_offset);
                        }
                    }
                    NotePlacement::LeftOf => {
                        if first > 0 {
                            constraints.push((
                                first - 1,
                                first,
                                space.note_offset.mul_add(2.0, note_w) + widths[first - 1] / 2.0,
                            ));
                        } else {
                            left_overhang[first] =
                                left_overhang[first].max(note_w + space.note_offset);
                        }
                    }
                    NotePlacement::Over => {
                        if let Some(&second) = note.participants.get(1) {
                            let (a, b) = (first.min(second), first.max(second));
                            if a != b {
                                constraints.push((
                                    a,
                                    b,
                                    2.0f64.mul_add(-space.note_offset, note_w),
                                ));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut centers = vec![0.0f64; count];
    if count > 0 {
        centers[0] = snap(widths[0] / 2.0 + left_overhang[0]);
    }
    constraints.sort_by_key(|c| (c.1, c.0));
    for _ in 0..4 {
        for &(a, b, dist) in &constraints {
            let deficit = centers[a] + dist - centers[b];
            if deficit > 1e-9 {
                let shift = if cells { deficit.ceil() } else { deficit };
                for center in &mut centers[b..] {
                    *center += shift;
                }
            }
        }
    }

    let mut lay = Layout {
        metrics,
        cells,
        backgrounds: Vec::new(),
        lines: Vec::new(),
        frames: Vec::new(),
        front: Vec::new(),
        min_x: 0.0,
        max_x: 0.0,
        open: Vec::new(),
    };
    let space = &Spacing::new(metrics);
    for i in 0..count {
        lay.extend_x(
            centers[i] - widths[i] / 2.0 - left_overhang[i],
            centers[i] + widths[i] / 2.0 + right_overhang[i],
        );
    }

    // Vertical start: title and box labels.
    let mut top = 0.0;
    if let Some(title) = &diagram.title {
        let label = Label::plain(title);
        let (_, h) = metrics.label_size(&label);
        let mid = f64::midpoint(lay.min_x, lay.max_x);
        lay.front.push(Item::Text(TextItem {
            pos: Point::new(if cells { mid.floor() + 0.5 } else { mid }, h / 2.0),
            anchor: Anchor::Middle,
            label,
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        top += h + metrics.pick(12.0, 1.0);
    }
    let box_label_h = diagram
        .boxes
        .iter()
        .map(|b| {
            if b.label.is_empty() {
                0.0
            } else {
                metrics.label_size(&b.label).1
            }
        })
        .fold(0.0, f64::max);
    let box_top = top;
    if !diagram.boxes.is_empty() {
        top += if cells {
            1.0
        } else {
            box_label_h + space.box_pad
        };
    }

    // Which participants appear late (created) or end early (destroyed).
    let mut created: Vec<bool> = vec![false; count];
    for event in &diagram.events {
        if let Event::Create(i) = event {
            created[*i] = true;
        }
    }
    let actor_top = top;
    let mut lifeline_start: Vec<f64> = vec![actor_top + space.actor_h - metrics.border; count];
    let mut lifeline_end: Vec<Option<f64>> = vec![None; count];
    let actor_items = |index: usize, y: f64, items: &mut Vec<Item>| {
        actor(
            diagram,
            index,
            Rect::new(
                snap(centers[index] - widths[index] / 2.0),
                y,
                widths[index],
                space.actor_h,
            ),
            metrics,
            items,
        );
    };
    let mut top_actors = Vec::new();
    for (i, _) in created.iter().enumerate().filter(|(_, c)| !**c) {
        actor_items(i, actor_top, &mut top_actors);
    }

    let mut y = actor_top + space.actor_h + space.top_gap;
    let mut activations: Vec<Vec<f64>> = vec![Vec::new(); count];
    let mut bars: Vec<(usize, f64, f64, usize)> = Vec::new();
    let mut pending_create: Vec<bool> = vec![false; count];
    let mut pending_destroy: Vec<bool> = vec![false; count];
    let mut number: Option<(u64, u64)> = config.show_sequence_numbers.then_some((1, 1));
    let half_act = space.activation_w / 2.0;
    // Where a message leaves (or, with `arrival`, reaches) a lifeline: the edge of its
    // innermost activation bar. In cells an arrowhead stops one column short of the bar's
    // border so the border stays drawn.
    let edge_at_depth = |index: usize, toward_right: bool, arrival: bool, depth: usize| {
        if depth == 0 {
            centers[index]
        } else {
            #[allow(clippy::cast_precision_loss)] // Nesting depth is small.
            let offset = (depth - 1) as f64 * half_act;
            let reach = if cells && arrival {
                half_act + 1.0
            } else {
                half_act
            };
            centers[index] + offset + if toward_right { reach } else { -reach }
        }
    };
    let edge_x = |index: usize, toward_right: bool, arrival: bool, activations: &Vec<Vec<f64>>| {
        let depth = activations[index].len();
        edge_at_depth(index, toward_right, arrival, depth)
    };
    // In cells, `activate` / `deactivate` right after a message start or end the bar at that
    // message's row, as the `+` / `-` shorthands do.
    let mut last_line: Option<f64> = None;
    for (event_index, event) in diagram.events.iter().enumerate() {
        let previous_line = last_line.take().filter(|_| cells);
        match event {
            Event::Autonumber { on, start, step } => {
                number = on.then(|| (start.unwrap_or(1), step.unwrap_or(1)));
            }
            Event::Create(i) => pending_create[*i] = true,
            Event::Destroy(i) => pending_destroy[*i] = true,
            Event::Activate(i) => {
                activations[*i].push(previous_line.unwrap_or(y));
                last_line = previous_line;
            }
            Event::Deactivate(i) => {
                if let Some(start) = activations[*i].pop() {
                    bars.push((*i, start, previous_line.unwrap_or(y), activations[*i].len()));
                }
                last_line = previous_line;
            }
            Event::Message(m) => {
                let activated_next = matches!(
                    diagram.events.get(event_index + 1),
                    Some(Event::Activate(target)) if *target == m.to
                ) && cells;
                let mut label = wrap_label(&m.text, config, metrics);
                let number_text = number.map(|(value, step)| {
                    number = Some((value + step, step));
                    value
                });
                if let (true, Some(value)) = (cells, number_text) {
                    let mut prefixed = Label::plain(&format!("{value}."));
                    if let Some(first) = label.lines.first() {
                        prefixed.lines[0][0].text.push(' ');
                        prefixed.lines[0].extend(first.iter().cloned());
                        prefixed.lines.extend(label.lines.iter().skip(1).cloned());
                    }
                    label = prefixed;
                }
                let (lw, lh) = if label.is_empty() {
                    (0.0, 0.0)
                } else {
                    metrics.label_size(&label)
                };
                y += lh;
                let line_y = y + space.label_gap;
                let creating = pending_create[m.to] && m.to != m.from;
                if m.from == m.to {
                    let x = edge_x(m.from, true, false, &activations);
                    let w = space.self_w;
                    let points = vec![
                        Point::new(x, line_y),
                        Point::new(x + w, line_y),
                        Point::new(x + w, line_y + space.self_h),
                        Point::new(x, line_y + space.self_h),
                    ];
                    if !label.is_empty() {
                        let pos = Point::new(
                            x + metrics.pick(8.0, 2.0),
                            line_y - lh / 2.0 - space.label_gap,
                        );
                        lay.text(pos, Anchor::Start, label, Role::Text);
                    }
                    lay.extend_x(x, x + w.max(lw + metrics.pick(8.0, 1.0)));
                    lay.lines.push(message_edge(m, points, cells));
                    if let (false, Some(value)) = (cells, number_text) {
                        lay.front.push(number_badge(x, line_y, value));
                    }
                    y = line_y + space.self_h + space.msg_after;
                } else {
                    let toward_right = centers[m.to] > centers[m.from];
                    let x1 = edge_x(m.from, toward_right, false, &activations);
                    let created_rect = creating.then(|| {
                        Rect::new(
                            snap(centers[m.to] - widths[m.to] / 2.0),
                            snap(line_y - space.actor_h / 2.0).max(y - lh),
                            widths[m.to],
                            space.actor_h,
                        )
                    });
                    let x2 = created_rect.map_or_else(
                        || {
                            edge_at_depth(
                                m.to,
                                !toward_right,
                                true,
                                activations[m.to].len() + usize::from(m.activate || activated_next),
                            )
                        },
                        |rect| match (cells, toward_right) {
                            (_, true) => rect.x,
                            (true, false) => rect.right() - 1.0,
                            (false, false) => rect.right(),
                        },
                    );
                    let line_y = created_rect
                        .map_or(line_y, |r| if cells { r.y + 1.0 } else { r.center().y });
                    if !label.is_empty() {
                        let mid = f64::midpoint(x1, x2);
                        let pos = Point::new(
                            if cells { mid.floor() + 0.5 } else { mid },
                            line_y - lh / 2.0 - space.label_gap,
                        );
                        lay.text(pos, Anchor::Middle, label, Role::Text);
                        lay.extend_x(mid - lw / 2.0, mid + lw / 2.0);
                    }
                    lay.extend_x(x1.min(x2), x1.max(x2));
                    lay.lines.push(message_edge(
                        m,
                        vec![Point::new(x1, line_y), Point::new(x2, line_y)],
                        cells,
                    ));
                    if let (false, Some(value)) = (cells, number_text) {
                        lay.front.push(number_badge(x1, line_y, value));
                    }
                    if let Some(rect) = created_rect {
                        actor(diagram, m.to, rect, metrics, &mut lay.front);
                        lifeline_start[m.to] = rect.bottom() - metrics.border;
                        pending_create[m.to] = false;
                        y = rect.bottom() + space.msg_after;
                    } else {
                        y = line_y + space.msg_after;
                    }
                }
                let line_y = if m.from == m.to {
                    y - space.msg_after - space.self_h
                } else {
                    y - space.msg_after
                };
                if m.deactivate
                    && let Some(start) = activations[m.from].pop()
                {
                    bars.push((m.from, start, line_y, activations[m.from].len()));
                }
                if m.activate {
                    activations[m.to].push(line_y);
                }
                last_line = Some(line_y);
                for who in [m.from, m.to] {
                    if pending_destroy[who] {
                        pending_destroy[who] = false;
                        lifeline_end[who] = Some(line_y);
                        let x = centers[who];
                        let s = metrics.pick(9.0, 0.0);
                        if cells {
                            lay.front.push(Item::Text(TextItem {
                                pos: Point::new(x + 0.5, line_y + 1.5),
                                label: Label::plain("×"),
                                role: Role::Edge,
                                scale: 1.0,
                                ..TextItem::default()
                            }));
                            lifeline_end[who] = Some(line_y + 1.0);
                            y = y.max(line_y + 3.0);
                        } else {
                            for (dx, dy) in [(s, s), (s, -s)] {
                                lay.front.push(Item::Line(LineItem {
                                    from: Point::new(x - dx, line_y + metrics.pick(14.0, 1.0) - dy),
                                    to: Point::new(x + dx, line_y + metrics.pick(14.0, 1.0) + dy),
                                    line: LineKind::Thick,
                                    role: Role::Edge,
                                    style: Style::default(),
                                }));
                            }
                            lifeline_end[who] = Some(line_y + 14.0);
                            y = y.max(line_y + 40.0);
                        }
                    }
                }
            }
            Event::Note(note) => {
                let label = wrap_label(&note.text, config, metrics);
                let (lw, lh) = metrics.label_size(&label);
                let w = 2.0f64.mul_add(metrics.border, 2.0f64.mul_add(space.note_pad, lw))
                    + metrics.pick(10.0, 2.0);
                let h = 2.0f64.mul_add(metrics.border, 2.0f64.mul_add(space.note_pad, lh));
                let first = note.participants[0];
                let x = match note.placement {
                    NotePlacement::RightOf => centers[first] + space.note_offset,
                    NotePlacement::LeftOf => centers[first] - space.note_offset - w,
                    NotePlacement::Over => {
                        let last = note.participants.last().copied().unwrap_or(first);
                        let lo = centers[first].min(centers[last]);
                        let hi = centers[first].max(centers[last]);
                        let span_w = if first == last {
                            w
                        } else {
                            2.0f64.mul_add(space.note_offset, hi - lo).max(w)
                        };
                        f64::midpoint(lo, hi) - span_w / 2.0
                    }
                };
                let w = if note.placement == NotePlacement::Over && note.participants.len() == 2 {
                    let lo = centers[note.participants[0]].min(centers[note.participants[1]]);
                    let hi = centers[note.participants[0]].max(centers[note.participants[1]]);
                    2.0f64.mul_add(space.note_offset, hi - lo).max(w)
                } else {
                    w
                };
                let rect = Rect::new(snap(x), snap(y), snap(w), h);
                lay.extend_x(rect.x, rect.right());
                lay.front.push(Item::Node(NodeItem {
                    id: String::new(),
                    shape: NodeShape::Note,
                    rect,
                    label,
                    role: Role::Note,
                    ..NodeItem::default()
                }));
                y = rect.bottom() + space.note_gap;
            }
            Event::BlockStart {
                kind, label, color, ..
            } => {
                let (_, lh) = if label.is_empty() {
                    (0.0, 0.0)
                } else {
                    metrics.label_size(label)
                };
                lay.open.push(Frame {
                    kind: *kind,
                    label: label.clone(),
                    color: color.clone(),
                    top: y,
                    branches: Vec::new(),
                    min_x: f64::INFINITY,
                    max_x: f64::NEG_INFINITY,
                });
                y += if *kind == BlockKind::Rect {
                    metrics.pick(10.0, 1.0)
                } else if cells {
                    1.0
                } else {
                    space.frame_label_h.max(lh + 8.0) + 8.0
                };
            }
            Event::Branch { kind, label } => {
                let branch_y = if cells { y } else { y + 4.0 };
                if let Some(frame) = lay.open.last_mut() {
                    frame.branches.push((branch_y, *kind, label.clone()));
                }
                y = branch_y
                    + if cells {
                        1.0
                    } else {
                        space.frame_label_h + 6.0
                    };
            }
            Event::BlockEnd => {
                let Some(frame) = lay.open.pop() else {
                    continue;
                };
                let bottom = if cells {
                    y
                } else {
                    y + space.frame_after - 10.0
                };
                let (mut lo, mut hi) = (frame.min_x, frame.max_x);
                if !lo.is_finite() {
                    lo = centers.first().copied().unwrap_or(0.0);
                    hi = centers.last().copied().unwrap_or(0.0);
                }
                let tag = frame_tag(&frame);
                let condition_w = if frame.label.is_empty() {
                    0.0
                } else {
                    metrics.label_size(&frame.label).0 + metrics.pick(24.0, 3.0)
                };
                let tag_w = metrics.text_width(&tag) + metrics.pick(40.0, 4.0) + condition_w;
                let x0 = snap(lo - space.frame_pad);
                let x1 = snap(hi + space.frame_pad).max(x0 + tag_w);
                let rect = Rect::new(
                    x0,
                    frame.top,
                    x1 - x0 + metrics.border,
                    bottom - frame.top + metrics.border,
                );
                draw_frame(&mut lay, &frame, rect, &tag);
                lay.extend_x(rect.x, rect.right());
                y = bottom + if cells { 2.0 } else { space.frame_after + 8.0 };
            }
        }
    }
    // In cells a bar's bottom border takes the row below its last message, so leave a row
    // above the mirrored actors when a bar reaches the end.
    let bar_at_end =
        cells && (bars.iter().any(|b| b.2 + 1.0 >= y) || activations.iter().any(|s| !s.is_empty()));
    let bottom_y = y + metrics.pick(8.0, if bar_at_end { 1.0 } else { 0.0 });
    for (i, stack) in activations.iter().enumerate() {
        for (depth, &start) in stack.iter().enumerate() {
            let end = if cells { bottom_y - 2.0 } else { bottom_y };
            bars.push((i, start, end, depth));
        }
    }
    let mirror = config.mirror_actors.unwrap_or(true);
    let mut bottom_actors = Vec::new();
    if mirror {
        for (i, _) in lifeline_end
            .iter()
            .enumerate()
            .filter(|(_, end)| end.is_none())
        {
            actor_items(i, bottom_y, &mut bottom_actors);
        }
    }
    let total_bottom = if mirror {
        bottom_y + space.actor_h
    } else {
        bottom_y
    };

    // Lifelines (split around activation bars in cells, which draw as boxes).
    for i in 0..count {
        let start = lifeline_start[i];
        let end = lifeline_end[i].unwrap_or(bottom_y);
        let x = centers[i];
        let mut segments = vec![(start, end)];
        if cells {
            let mut intervals: Vec<(f64, f64)> = bars
                .iter()
                .filter(|b| b.0 == i)
                .map(|b| (b.1 - 1.0, b.2 + 1.0))
                .collect();
            intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut merged: Vec<(f64, f64)> = Vec::new();
            for (a, b) in intervals {
                if let Some(last) = merged.last_mut()
                    && a <= last.1
                {
                    last.1 = last.1.max(b);
                    continue;
                }
                merged.push((a, b));
            }
            segments.clear();
            let mut cursor = start;
            for (a, b) in merged {
                if a > cursor {
                    segments.push((cursor, a));
                }
                cursor = cursor.max(b);
            }
            if cursor < end {
                segments.push((cursor, end));
            }
        }
        for (a, b) in segments {
            lay.lines.insert(
                0,
                Item::Line(LineItem {
                    from: Point::new(x, a),
                    to: Point::new(x, b),
                    line: LineKind::Dotted,
                    role: Role::Lifeline,
                    style: Style::default(),
                }),
            );
        }
    }
    for &(i, start, end, depth) in &bars {
        #[allow(clippy::cast_precision_loss)] // Nesting depth is small.
        let x = (depth as f64).mul_add(half_act, centers[i] - half_act);
        // In cells the bar is a box three columns wide around the lifeline. It starts a row
        // above its first message and ends a row below its last, so messages meet its walls.
        let rect = if cells {
            Rect::new(
                x,
                start - 1.0,
                half_act.mul_add(2.0, 1.0),
                end - start + 3.0,
            )
        } else {
            Rect::new(x, start, space.activation_w, (end - start).max(2.0))
        };
        lay.frames.push(Item::Rect(RectItem {
            rect,
            role: Role::Activation,
            ..RectItem::default()
        }));
    }

    // Participant boxes.
    for group in &diagram.boxes {
        if group.members.is_empty() {
            continue;
        }
        let lo = group
            .members
            .iter()
            .map(|&i| snap(centers[i] - widths[i] / 2.0))
            .fold(f64::INFINITY, f64::min)
            - space.box_pad;
        let hi = group
            .members
            .iter()
            .map(|&i| snap(centers[i] - widths[i] / 2.0) + widths[i])
            .fold(f64::NEG_INFINITY, f64::max)
            + space.box_pad;
        let rect = Rect::new(
            lo,
            box_top,
            hi - lo,
            total_bottom - box_top + if cells { 1.0 } else { space.box_pad },
        );
        let style = group
            .color
            .as_deref()
            .filter(|color| *color != "transparent")
            .map(|color| Style::parse(&format!("fill:{color}")))
            .unwrap_or_default();
        lay.backgrounds.insert(
            0,
            Item::Rect(RectItem {
                rect,
                role: Role::Cluster,
                style,
                outline_only: group.color.as_deref() == Some("transparent") || cells,
                line: if cells {
                    LineKind::Dotted
                } else {
                    LineKind::Solid
                },
                ..RectItem::default()
            }),
        );
        if !group.label.is_empty() {
            let pos = if cells {
                Point::new(rect.x + 1.0, box_top + 0.5)
            } else {
                Point::new(
                    rect.center().x,
                    box_top + box_label_h / 2.0 + space.box_pad / 2.0,
                )
            };
            let label = if cells {
                Label::plain(&format!(" {} ", group.label.to_plain().replace('\n', " ")))
            } else {
                group.label.clone()
            };
            lay.front.push(Item::Text(TextItem {
                pos,
                anchor: if cells { Anchor::Start } else { Anchor::Middle },
                label,
                role: Role::Text,
                scale: 1.0,
                bold: true,
                ..TextItem::default()
            }));
        }
        lay.extend_x(rect.x, rect.right());
    }

    // Assemble and normalise.
    let mut items = Vec::new();
    items.append(&mut lay.backgrounds);
    items.append(&mut lay.lines);
    items.append(&mut lay.frames);
    items.append(&mut top_actors);
    items.append(&mut bottom_actors);
    items.append(&mut lay.front);
    let pad = metrics.diagram_pad;
    let min_x = lay.min_x.min(0.0);
    let mut scene = Scene {
        width: lay.max_x - min_x,
        height: total_bottom + if cells { 1.0 } else { 0.0 },
        units: metrics.units,
        items,
        ..Scene::default()
    };
    let dx = if cells {
        (pad - min_x).round()
    } else {
        pad - min_x
    };
    scene.translate(dx, pad);
    scene.width = 2.0f64.mul_add(pad, scene.width).ceil();
    scene.height = 2.0f64.mul_add(pad, scene.height);
    scene
}

#[cfg(feature = "layout")]
fn frame_tag(frame: &Frame) -> String {
    frame.kind.keyword().to_string()
}

#[cfg(feature = "layout")]
#[allow(clippy::too_many_lines)] // Pixel and cell frame drawing side by side.
fn draw_frame(lay: &mut Layout<'_>, frame: &Frame, rect: Rect, tag: &str) {
    let cells = lay.cells;
    let metrics = lay.metrics;
    if frame.kind == BlockKind::Rect {
        let style = frame
            .color
            .as_deref()
            .map(|c| Style::parse(&format!("fill:{c}")))
            .unwrap_or_default();
        lay.backgrounds.insert(
            0,
            Item::Rect(RectItem {
                rect,
                role: Role::SeriesBackground(0),
                style,
                outline_only: cells,
                line: LineKind::Dotted,
                ..RectItem::default()
            }),
        );
        return;
    }
    lay.frames.push(Item::Rect(RectItem {
        rect,
        role: Role::Frame,
        outline_only: true,
        ..RectItem::default()
    }));
    let condition = frame.label.to_plain().replace('\n', " ");
    if cells {
        let text = if condition.is_empty() {
            format!(" {tag} ")
        } else {
            format!(" {tag} [{condition}] ")
        };
        lay.front.push(Item::Text(TextItem {
            pos: Point::new(rect.x + 1.0, rect.y + 0.5),
            anchor: Anchor::Start,
            label: Label::plain(&text),
            role: Role::FrameLabel,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        for (y, _, label) in &frame.branches {
            lay.frames.push(Item::Line(LineItem {
                from: Point::new(rect.x, *y),
                to: Point::new(rect.right() - 1.0, *y),
                line: LineKind::Dotted,
                role: Role::Frame,
                style: Style::default(),
            }));
            let text = label.to_plain().replace('\n', " ");
            if !text.is_empty() {
                lay.front.push(Item::Text(TextItem {
                    pos: Point::new(rect.x + 1.0, y + 0.5),
                    anchor: Anchor::Start,
                    label: Label::plain(&format!(" [{text}] ")),
                    role: Role::FrameLabel,
                    scale: 1.0,
                    ..TextItem::default()
                }));
            }
        }
        return;
    }
    let tag_w = metrics.text_width(tag) + 20.0;
    let tag_h = 22.0;
    lay.frames.push(Item::Polygon(PolygonItem {
        points: vec![
            Point::new(rect.x, rect.y),
            Point::new(rect.x + tag_w, rect.y),
            Point::new(rect.x + tag_w, rect.y + tag_h - 7.0),
            Point::new(rect.x + tag_w - 7.0, rect.y + tag_h),
            Point::new(rect.x, rect.y + tag_h),
        ],
        role: Role::FrameLabel,
        style: Style::default(),
    }));
    lay.front.push(Item::Text(TextItem {
        pos: Point::new(rect.x + tag_w / 2.0 - 3.0, rect.y + tag_h / 2.0),
        anchor: Anchor::Middle,
        label: Label::plain(tag),
        role: Role::Text,
        scale: 0.9,
        bold: true,
        ..TextItem::default()
    }));
    if !condition.is_empty() {
        let (_, lh) = metrics.label_size(&frame.label);
        let mut label = frame.label.clone();
        bracket(&mut label);
        lay.front.push(Item::Text(TextItem {
            pos: Point::new(
                rect.center()
                    .x
                    .max(rect.x + tag_w + metrics.text_width(&condition) / 2.0 + 14.0),
                rect.y + lh / 2.0 + 4.0,
            ),
            anchor: Anchor::Middle,
            label,
            role: Role::Text,
            scale: 1.0,
            ..TextItem::default()
        }));
    }
    for (y, _, label) in &frame.branches {
        lay.frames.push(Item::Line(LineItem {
            from: Point::new(rect.x, *y),
            to: Point::new(rect.right(), *y),
            line: LineKind::Dotted,
            role: Role::Frame,
            style: Style::default(),
        }));
        if !label.is_empty() {
            let (_, lh) = metrics.label_size(label);
            let mut label = label.clone();
            bracket(&mut label);
            lay.front.push(Item::Text(TextItem {
                pos: Point::new(rect.center().x, y + lh / 2.0 + 4.0),
                anchor: Anchor::Middle,
                label,
                role: Role::Text,
                scale: 1.0,
                ..TextItem::default()
            }));
        }
    }
}

#[cfg(feature = "layout")]
fn bracket(label: &mut Label) {
    if let Some(first) = label.lines.first_mut().and_then(|l| l.first_mut()) {
        first.text.insert(0, '[');
    }
    if let Some(last) = label.lines.last_mut().and_then(|l| l.last_mut()) {
        last.text.push(']');
    }
}

#[cfg(feature = "layout")]
fn number_badge(x: f64, y: f64, value: u64) -> Item {
    Item::Circle(CircleItem {
        center: Point::new(x, y),
        radius: 9.0,
        role: Role::SequenceNumber,
        style: Style::default(),
        label: Some(Label::plain(&value.to_string())),
    })
}

#[cfg(feature = "layout")]
fn message_edge(message: &Message, points: Vec<Point>, cells: bool) -> Item {
    Item::Edge(EdgeItem {
        id: String::new(),
        points,
        curve: if message.from == message.to && !cells {
            CurveStyle::Basis
        } else {
            CurveStyle::Linear
        },
        line: message.arrow.line,
        start: message.arrow.start,
        end: message.arrow.end,
        role: Role::Edge,
        vertical: false,
        ..EdgeItem::default()
    })
}

#[cfg(feature = "layout")]
/// Draw a participant box (or figure) in `rect`.
#[allow(clippy::too_many_lines)] // One figure per participant kind.
fn actor(
    diagram: &SequenceDiagram,
    index: usize,
    rect: Rect,
    metrics: &Metrics<'_>,
    items: &mut Vec<Item>,
) {
    let participant = &diagram.participants[index];
    let cells = metrics.is_cells();
    let shape = match participant.kind {
        ParticipantKind::Participant => NodeShape::Rect,
        ParticipantKind::Actor => {
            if cells {
                NodeShape::Stadium
            } else {
                NodeShape::Text
            }
        }
        ParticipantKind::Boundary => {
            if cells {
                NodeShape::Asymmetric
            } else {
                NodeShape::Text
            }
        }
        ParticipantKind::Control | ParticipantKind::Entity => {
            if cells {
                NodeShape::Circle
            } else {
                NodeShape::Text
            }
        }
        ParticipantKind::Database => NodeShape::Cylinder,
        ParticipantKind::Collections => NodeShape::StackedRect,
        ParticipantKind::Queue => NodeShape::HorizontalCylinder,
    };
    if shape != NodeShape::Text {
        items.push(Item::Node(NodeItem {
            id: participant.id.clone(),
            shape,
            rect,
            label: participant.label.clone(),
            role: Role::Actor,
            ..NodeItem::default()
        }));
        return;
    }
    // Pixel figures: icon in the upper part, label underneath.
    let (_, lh) = metrics.label_size(&participant.label);
    let cx = rect.center().x;
    let icon_bottom = rect.bottom() - lh - 4.0;
    let r = ((icon_bottom - rect.y) * 0.22).clamp(6.0, 14.0);
    let line = |from: Point, to: Point| {
        Item::Line(LineItem {
            from,
            to,
            line: LineKind::Solid,
            role: Role::Actor,
            style: Style::default(),
        })
    };
    match participant.kind {
        ParticipantKind::Actor => {
            let head = Point::new(cx, rect.y + r + 2.0);
            items.push(Item::Circle(CircleItem {
                center: head,
                radius: r,
                role: Role::Actor,
                style: Style::default(),
                label: None,
            }));
            let neck = head.y + r;
            let hip = r.mul_add(-1.2, icon_bottom);
            items.push(line(Point::new(cx, neck), Point::new(cx, hip)));
            items.push(line(
                Point::new(r.mul_add(-1.4, cx), r.mul_add(0.6, neck)),
                Point::new(r.mul_add(1.4, cx), r.mul_add(0.6, neck)),
            ));
            items.push(line(Point::new(cx, hip), Point::new(cx - r, icon_bottom)));
            items.push(line(Point::new(cx, hip), Point::new(cx + r, icon_bottom)));
        }
        kind => {
            let center = Point::new(cx, f64::midpoint(rect.y, icon_bottom));
            let radius = r * 1.3;
            items.push(Item::Circle(CircleItem {
                center,
                radius,
                role: Role::Actor,
                style: Style::default(),
                label: None,
            }));
            match kind {
                ParticipantKind::Boundary => {
                    items.push(line(
                        Point::new(radius.mul_add(-1.6, cx), center.y - radius),
                        Point::new(radius.mul_add(-1.6, cx), center.y + radius),
                    ));
                    items.push(line(
                        Point::new(radius.mul_add(-1.6, cx), center.y),
                        Point::new(cx - radius, center.y),
                    ));
                }
                ParticipantKind::Control => {
                    let top = Point::new(cx, center.y - radius);
                    items.push(line(top, Point::new(cx + 5.0, top.y - 4.0)));
                    items.push(line(top, Point::new(cx + 5.0, top.y + 4.0)));
                }
                _ => items.push(line(
                    Point::new(cx - radius, center.y + radius + 2.0),
                    Point::new(cx + radius, center.y + radius + 2.0),
                )),
            }
        }
    }
    items.push(Item::Text(TextItem {
        pos: Point::new(cx, rect.bottom() - lh / 2.0),
        anchor: Anchor::Middle,
        label: participant.label.clone(),
        role: Role::Text,
        scale: 1.0,
        ..TextItem::default()
    }));
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(diagram: &SequenceDiagram) -> usize {
    diagram.participants.len() + diagram.events.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn parse_str(source: &str) -> ParseResult<SequenceDiagram> {
        parse(&preprocess(source)?)
    }

    #[test]
    fn arrows_and_activations() {
        let d = parse_str(
            "sequenceDiagram\n  Alice->>+John: Hello\n  John-->>-Alice: Hi\n  A-xB: x\n  A--)B: async\n  A<<->>B: both\n  A->B\n",
        )
        .unwrap();
        assert_eq!(d.participants.len(), 4);
        let Event::Message(first) = &d.events[0] else {
            panic!()
        };
        assert!(first.activate);
        assert_eq!(first.arrow.end, Marker::Arrow);
        let Event::Message(second) = &d.events[1] else {
            panic!()
        };
        assert!(second.deactivate);
        assert_eq!(second.arrow.line, LineKind::Dotted);
        let ends: Vec<(Marker, Marker)> = d
            .events
            .iter()
            .filter_map(|e| {
                if let Event::Message(m) = e {
                    Some((m.arrow.start, m.arrow.end))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(ends[2].1, Marker::Cross);
        assert_eq!(ends[3].1, Marker::OpenArrow);
        assert_eq!(ends[4], (Marker::Arrow, Marker::Arrow));
        assert_eq!(ends[5], (Marker::None, Marker::None));
    }

    #[test]
    fn participants_boxes_and_blocks() {
        let d = parse_str(
            "sequenceDiagram\n  box Aqua Group\n  participant A as Alice\n  actor B@{ \"type\": \"database\" }\n  end\n  loop Every minute\n    A->>B: ping\n  end\n  alt ok\n    B->>A: yes\n  else no\n    B->>A: no\n  end\n  Note over A,B: shared\n  autonumber 10 5\n",
        )
        .unwrap();
        assert_eq!(d.boxes[0].color.as_deref(), Some("Aqua"));
        assert_eq!(d.boxes[0].members, vec![0, 1]);
        assert_eq!(d.participants[0].label.to_plain(), "Alice");
        assert_eq!(d.participants[1].kind, ParticipantKind::Database);
        assert!(matches!(
            d.events[0],
            Event::BlockStart {
                kind: BlockKind::Loop,
                ..
            }
        ));
        assert!(d.events.iter().any(|e| matches!(
            e,
            Event::Branch {
                kind: BranchKind::Else,
                ..
            }
        )));
        assert!(d.events.iter().any(|e| matches!(
            e,
            Event::Autonumber {
                start: Some(10),
                step: Some(5),
                ..
            }
        )));
    }

    #[test]
    fn errors() {
        assert!(
            parse_str("sequenceDiagram\n  loop x\n  A->>B: y\n")
                .unwrap_err()
                .message
                .contains("not closed")
        );
        assert!(
            parse_str("sequenceDiagram\n  else\n")
                .unwrap_err()
                .message
                .contains("outside")
        );
        assert!(
            parse_str("sequenceDiagram\n  A->>B: hi\n  deactivate B\n")
                .unwrap_err()
                .message
                .contains("not active")
        );
        assert!(
            parse_str("sequenceDiagram\n  just words\n")
                .unwrap_err()
                .message
                .contains("unexpected")
        );
        assert!(
            parse_str("sequenceDiagram\n  ->>B: x\n")
                .unwrap_err()
                .message
                .contains("sender")
        );
    }

    #[test]
    fn statements_split_on_semicolons_but_not_entities() {
        let d = parse_str("sequenceDiagram\n  A->>B: a #59; b; B->>A: c\n").unwrap();
        assert_eq!(d.events.len(), 2);
        let Event::Message(m) = &d.events[0] else {
            panic!()
        };
        assert_eq!(m.text.to_plain(), "a ; b");
    }

    #[cfg(feature = "layout")]
    #[test]
    fn layouts_do_not_overlap_actors() {
        let d = parse_str("sequenceDiagram\n  participant Alice\n  participant Bob\n  Alice->>Bob: a much longer message text here\n").unwrap();
        for metrics in [Metrics::pixels(), Metrics::cells()] {
            let scene = layout(&d, &Config::default(), &metrics);
            let nodes: Vec<_> = scene.nodes().collect();
            assert_eq!(nodes.len(), 4);
            assert!(!nodes[0].rect.overlaps(&nodes[1].rect));
            assert!(
                nodes[1].rect.x - nodes[0].rect.right()
                    >= metrics.text_width("a much longer message text here") - nodes[0].rect.width
            );
        }
    }
}
