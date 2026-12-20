//! Packet diagrams (`packet-beta` / `packet`): AST, parser, and a bit-grid layout.
//!
//! A packet is a list of contiguous bit fields (`0-15: "Source Port"`, `16: "Flag"`, or the
//! relative `+8: "Length"`). The layout wraps the fields into rows of `packet.bitsPerRow` bits
//! (32 by default), splitting a field that crosses a row boundary into one block per row.

#[cfg(feature = "layout")]
use super::gantt::{text_item, truncate};
#[cfg(feature = "layout")]
use crate::config::{Config, ConfigValue};
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::model::{NodeShape, Role};
use crate::parse_util::lines_from;
#[cfg(feature = "layout")]
use crate::scene::{Anchor, Item, NodeItem, Point, Rect, RectItem, Scene, TextItem, Units};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::text::{Label, str_cells};
use crate::text::{decode_entities, sanitize};

/// One bit field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacketField {
    /// First bit (inclusive).
    pub start: u32,
    /// Last bit (inclusive).
    pub end: u32,
    /// Field name.
    pub label: String,
    /// Source span of the field line.
    pub span: Span,
}

impl PacketField {
    /// Number of bits in the field.
    #[must_use]
    pub const fn bits(&self) -> u32 {
        self.end - self.start + 1
    }
}

/// A parsed packet diagram.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Packet {
    /// `title`.
    pub title: Option<String>,
    /// Fields in bit order; contiguous from bit 0.
    pub fields: Vec<PacketField>,
}

impl Packet {
    /// Total number of bits.
    #[must_use]
    pub fn total_bits(&self) -> u32 {
        self.fields.last().map_or(0, |f| f.end + 1)
    }
}

/// Largest bit index accepted (keeps layouts bounded).
const MAX_BIT: u32 = 1 << 20;

fn parse_bit(text: &str, span: Span) -> ParseResult<u32> {
    let text = text.trim();
    text.parse::<u32>()
        .ok()
        .filter(|bit| *bit <= MAX_BIT)
        .ok_or_else(|| {
            ParseError::new(span, format!("`{text}` is not a bit number"))
                .with_help("bits are whole numbers such as `0-15` or `16`")
        })
}

/// Parse a packet diagram.
///
/// # Errors
/// Returns an error for malformed fields, unquoted labels, and fields that are not contiguous
/// (gaps or overlaps), as Mermaid does.
pub fn parse(pre: &Preprocessed) -> ParseResult<Packet> {
    let src = pre.body.as_str();
    let mut packet = Packet::default();
    let line_end = src[pre.keyword_span.end..]
        .find('\n')
        .map_or(src.len(), |i| pre.keyword_span.end + i);
    let header = src[pre.keyword_span.end..line_end].trim();
    if !header.is_empty() {
        return Err(ParseError::new(
            Span::new(pre.keyword_span.end, line_end),
            format!("unexpected `{header}` after packet-beta"),
        ));
    }
    let mut next: u32 = 0;
    for (span, line) in lines_from(src, line_end) {
        let line = line.trim_end_matches(';').trim();
        if let Some(rest) = line.strip_prefix("title")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            packet.title = Some(sanitize(&decode_entities(rest.trim())));
            continue;
        }
        let Some(colon) = line.find(':') else {
            return Err(ParseError::new(span, format!("unexpected `{line}`"))
                .with_help("fields are written as `0-15: \"Source Port\"`, `16: \"Flag\"` or `+8: \"Length\"`"));
        };
        let (range, label_text) = (line[..colon].trim(), line[colon + 1..].trim());
        let (start, end) = if let Some(count) = range.strip_prefix('+') {
            let count = parse_bit(count, span)?;
            if count == 0 {
                return Err(
                    ParseError::new(span, "a relative field needs at least one bit")
                        .with_help("write `+8: \"Length\"` for an 8-bit field"),
                );
            }
            (next, next + count - 1)
        } else if let Some((a, b)) = range.split_once('-') {
            (parse_bit(a, span)?, parse_bit(b, span)?)
        } else {
            let bit = parse_bit(range, span)?;
            (bit, bit)
        };
        if end < start {
            return Err(ParseError::new(
                span,
                format!("packet block {start} - {end} is invalid: the end is before the start"),
            ));
        }
        if start != next {
            return Err(ParseError::new(
                span,
                format!(
                    "packet block {start} - {end} is not contiguous; it should start from {next}"
                ),
            )
            .with_help("fields must follow each other without gaps or overlaps"));
        }
        let Some(inner) = label_text
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
        else {
            return Err(ParseError::new(
                span,
                format!("the label of block {start} - {end} must be quoted"),
            )
            .with_help("write the label in double quotes, for example `0-15: \"Source Port\"`"));
        };
        packet.fields.push(PacketField {
            start,
            end,
            label: sanitize(&decode_entities(inner)),
            span,
        });
        next = end + 1;
    }
    Ok(packet)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub fn element_count(packet: &Packet) -> usize {
    packet.fields.len() + usize::try_from(packet.total_bits() / 8).unwrap_or(usize::MAX)
}

#[cfg(feature = "layout")]
struct Options {
    bits_per_row: u32,
    row_height: f64,
    bit_width: f64,
    padding_x: f64,
    padding_y: f64,
    show_bits: bool,
}

#[cfg(feature = "layout")]
fn options(config: &Config) -> Options {
    let section = config.raw.get("packet");
    let number = |key: &str| {
        section
            .and_then(|s| s.get(key))
            .and_then(ConfigValue::as_f64)
    };
    Options {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped first.
        bits_per_row: number("bitsPerRow").map_or(32, |v| v.clamp(1.0, 256.0) as u32),
        row_height: number("rowHeight").map_or(32.0, |v| v.clamp(8.0, 400.0)),
        bit_width: number("bitWidth").map_or(32.0, |v| v.clamp(4.0, 400.0)),
        padding_x: number("paddingX").map_or(5.0, |v| v.clamp(0.0, 100.0)),
        padding_y: number("paddingY").map_or(5.0, |v| v.clamp(0.0, 100.0)),
        show_bits: section
            .and_then(|s| s.get("showBits"))
            .and_then(ConfigValue::as_bool)
            .unwrap_or(true),
    }
}

#[cfg(feature = "layout")]
/// One block: a field's part within one row (row, first bit, last bit, field index).
fn blocks(packet: &Packet, bits_per_row: u32) -> Vec<(u32, u32, u32, usize)> {
    let mut out = Vec::new();
    for (index, field) in packet.fields.iter().enumerate() {
        let mut start = field.start;
        while start <= field.end {
            let row = start / bits_per_row;
            let row_end = (row + 1) * bits_per_row - 1;
            let end = field.end.min(row_end);
            out.push((row, start, end, index));
            start = end + 1;
        }
    }
    out
}

#[cfg(feature = "layout")]
/// Lay out a packet diagram.
#[must_use]
pub fn layout(packet: &Packet, config: &Config, metrics: &Metrics<'_>) -> Scene {
    let options = options(config);
    if metrics.is_cells() {
        layout_cells(packet, &options)
    } else {
        layout_pixels(packet, &options, metrics)
    }
}

#[cfg(feature = "layout")]
#[allow(clippy::cast_precision_loss)] // Bit and row counts are small.
fn layout_pixels(packet: &Packet, options: &Options, metrics: &Metrics<'_>) -> Scene {
    let pad = metrics.diagram_pad.max(8.0);
    let bits_h = if options.show_bits { 14.0 } else { 0.0 };
    let title_h = if packet.title.is_some() { 32.0 } else { 0.0 };
    let row_h = options.row_height + options.padding_y + bits_h;
    let mut scene = Scene {
        units: metrics.units,
        ..Scene::default()
    };
    let top = pad + title_h;
    let mut rows = 0;
    for (row, start, end, index) in blocks(packet, options.bits_per_row) {
        rows = rows.max(row + 1);
        let first = f64::from(start - row * options.bits_per_row);
        let count = f64::from(end - start + 1);
        let x = first.mul_add(options.bit_width, pad + options.padding_x / 2.0);
        let y = f64::from(row).mul_add(row_h, top + bits_h);
        let w = count.mul_add(options.bit_width, -options.padding_x);
        scene.items.push(Item::Node(NodeItem {
            id: format!("field-{index}-{row}"),
            shape: NodeShape::Rect,
            rect: Rect::new(x, y, w.max(1.0), options.row_height),
            label: Label::plain(&packet.fields[index].label),
            role: Role::Node,
            ..NodeItem::default()
        }));
        if options.show_bits {
            let bit_label = |bit: u32, pos: f64, anchor: Anchor| {
                Item::Text(TextItem {
                    pos: Point::new(pos, y - 7.0),
                    anchor,
                    label: Label::plain(&bit.to_string()),
                    role: Role::MutedText,
                    scale: 0.7,
                    ..TextItem::default()
                })
            };
            if start == end {
                scene
                    .items
                    .push(bit_label(start, x + w / 2.0, Anchor::Middle));
            } else {
                scene.items.push(bit_label(start, x, Anchor::Start));
                scene.items.push(bit_label(end, x + w, Anchor::End));
            }
        }
    }
    let width = f64::from(options.bits_per_row).mul_add(options.bit_width, 2.0 * pad);
    let height = f64::from(rows).mul_add(row_h, top) + pad;
    if let Some(title) = &packet.title {
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(width / 2.0, pad + title_h / 2.0),
            anchor: Anchor::Middle,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.1,
            bold: true,
            ..TextItem::default()
        }));
    }
    scene.width = width.max(
        2.0f64.mul_add(
            pad,
            packet
                .title
                .as_deref()
                .map_or(0.0, |t| metrics.text_width(t) * 1.1),
        ),
    );
    scene.height = height;
    scene
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)] // Small cell counts.
#[cfg(feature = "layout")]
fn layout_cells(packet: &Packet, options: &Options) -> Scene {
    // Two columns per bit, so adjacent blocks share their border column.
    let cols_per_bit = 2.0;
    let mut scene = Scene {
        units: Units::Cells,
        ..Scene::default()
    };
    let width = f64::from(options.bits_per_row).mul_add(cols_per_bit, 1.0);
    let top = if let Some(title) = &packet.title {
        scene.items.push(Item::Text(TextItem {
            pos: Point::new((width / 2.0).floor() + 0.5, 0.5),
            anchor: Anchor::Middle,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        2.0
    } else {
        0.0
    };
    let bits_h = if options.show_bits { 1.0 } else { 0.0 };
    // Without bit numbers, rows share their borders; with them, each row adds its numbers
    // line above a full box.
    let row_h = if options.show_bits { 4.0 } else { 2.0 };
    let mut rows = 0;
    let mut last_bits_end: Vec<f64> = Vec::new();
    for (row, start, end, index) in blocks(packet, options.bits_per_row) {
        rows = rows.max(row + 1);
        let first = f64::from(start - row * options.bits_per_row);
        let count = f64::from(end - start + 1);
        let x = first * cols_per_bit;
        let w = count.mul_add(cols_per_bit, 1.0);
        let y = f64::from(row).mul_add(row_h, top + bits_h);
        scene.items.push(Item::Rect(RectItem {
            rect: Rect::new(x, y, w, 3.0),
            role: Role::Node,
            ..RectItem::default()
        }));
        let room = (w as usize).saturating_sub(2);
        let label = truncate(&packet.fields[index].label, room);
        if room > 0 && !label.is_empty() {
            scene.items.push(text_item(
                (x + w / 2.0).floor() + 0.5,
                y + 1.5,
                Anchor::Middle,
                &label,
                Role::Text,
            ));
        }
        if options.show_bits {
            let row_index = row as usize;
            if last_bits_end.len() <= row_index {
                last_bits_end.resize(row_index + 1, f64::NEG_INFINITY);
            }
            let label_y = y - 0.5;
            let start_text = start.to_string();
            if x > last_bits_end[row_index] {
                scene.items.push(text_item(
                    x,
                    label_y,
                    Anchor::Start,
                    &start_text,
                    Role::MutedText,
                ));
                last_bits_end[row_index] = x + str_cells(&start_text) as f64;
            }
            if end != start {
                let end_text = end.to_string();
                let end_x = x + w - str_cells(&end_text) as f64;
                if end_x > last_bits_end[row_index] {
                    scene.items.push(text_item(
                        end_x,
                        label_y,
                        Anchor::Start,
                        &end_text,
                        Role::MutedText,
                    ));
                    last_bits_end[row_index] = end_x + str_cells(&end_text) as f64;
                }
            }
        }
    }
    scene.width = width.max(packet.title.as_deref().map_or(0.0, |t| str_cells(t) as f64));
    scene.height = f64::from(rows).mul_add(row_h, top) + 1.0;
    scene
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn packet(source: &str) -> ParseResult<Packet> {
        parse(&preprocess(source).unwrap())
    }

    #[test]
    fn parses_ranges_single_bits_and_relative_fields() {
        let p = packet(
            "packet-beta\ntitle UDP Packet\n0-15: \"Source Port\"\n16-31: \"Destination Port\"\n32: \"Flag\"\n+7: \"Rest\"\n+8: \"Data\"",
        )
        .unwrap();
        assert_eq!(p.title.as_deref(), Some("UDP Packet"));
        assert_eq!(p.fields.len(), 5);
        assert_eq!((p.fields[2].start, p.fields[2].end), (32, 32));
        assert_eq!((p.fields[3].start, p.fields[3].end), (33, 39));
        assert_eq!((p.fields[4].start, p.fields[4].end), (40, 47));
        assert_eq!(p.total_bits(), 48);
    }

    #[test]
    fn rejects_gaps_overlaps_and_unquoted_labels() {
        let gap = packet("packet-beta\n0-15: \"A\"\n17-31: \"B\"").unwrap_err();
        assert!(
            gap.message.contains("should start from 16"),
            "{}",
            gap.message
        );
        let overlap = packet("packet-beta\n0-15: \"A\"\n10-31: \"B\"").unwrap_err();
        assert!(overlap.message.contains("not contiguous"));
        assert!(packet("packet-beta\n0-15: Source").is_err());
        assert!(packet("packet-beta\n5-2: \"Backwards\"").is_err());
        assert!(packet("packet-beta\n+0: \"Empty\"").is_err());
    }

    #[cfg(feature = "layout")]
    #[test]
    fn splits_fields_across_rows() {
        let p = packet("packet-beta\n0-15: \"A\"\n16-47: \"B\"").unwrap();
        let b = blocks(&p, 32);
        assert_eq!(b, vec![(0, 0, 15, 0), (0, 16, 31, 1), (1, 32, 47, 1)]);
    }
}
