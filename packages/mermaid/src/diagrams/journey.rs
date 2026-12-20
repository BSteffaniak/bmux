//! User journeys (`journey`): AST, parser, and layout.
//!
//! Tasks run left to right under their section headers. Each task's score (1–5) places a
//! face above the task (higher scores sit higher; happy, neutral or sad), and the actors who
//! take part appear as coloured dots, explained by a legend on the left.

#[cfg(feature = "layout")]
use crate::config::Config;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::model::{LineKind, Marker, NodeShape, Role};
use crate::parse_util::{after_keyword_line, lines_from};
#[cfg(feature = "layout")]
use crate::scene::{
    Anchor, CircleItem, EdgeItem, Item, LineItem, NodeItem, Point, PolylineItem, Rect, Scene,
    TextItem,
};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
use crate::text::{Label, decode_entities, parse_label, sanitize};

/// A task.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Task {
    /// Task text.
    pub name: Label,
    /// Satisfaction score (conventionally 1–5).
    pub score: i64,
    /// Indices into [`Journey::actors`].
    pub actors: Vec<usize>,
    /// Source span.
    pub span: Span,
}

/// A section of tasks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JourneySection {
    /// Title (`None` for tasks before any `section`).
    pub title: Option<Label>,
    /// Tasks.
    pub tasks: Vec<Task>,
}

/// A parsed user journey.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Journey {
    /// `title`.
    pub title: Option<String>,
    /// Sections.
    pub sections: Vec<JourneySection>,
    /// Actor names in first-mention order.
    pub actors: Vec<String>,
}

/// Parse a user journey.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<Journey> {
    let src = pre.body.as_str();
    let start = after_keyword_line(src, pre.keyword_span.end);
    let tail = src[pre.keyword_span.end..start].trim();
    if !tail.is_empty() {
        let at = pre.keyword_span.end + src[pre.keyword_span.end..].find(tail).unwrap_or(0);
        return Err(ParseError::new(
            Span::new(at, at + tail.len()),
            "unexpected text after `journey`",
        ));
    }
    let mut journey = Journey::default();
    for (span, line) in lines_from(src, start) {
        if let Some(rest) = keyword(line, "title") {
            journey.title = Some(sanitize(&decode_entities(rest)));
            continue;
        }
        if let Some(rest) = keyword(line, "section") {
            journey.sections.push(JourneySection {
                title: Some(parse_label(rest, false)),
                tasks: Vec::new(),
            });
            continue;
        }
        let mut parts = line.splitn(3, ':');
        let name = parts.next().unwrap_or("").trim();
        let (Some(score), actors) = (parts.next(), parts.next()) else {
            return Err(
                ParseError::new(span, "expected a task: `Task name: score: actors`")
                    .with_help("for example `Make tea: 5: Me`"),
            );
        };
        if name.is_empty() {
            return Err(ParseError::new(span, "task name is empty"));
        }
        let score = score.trim().parse::<i64>().map_err(|_| {
            let at = span.start + line.find(':').map_or(0, |i| i + 1);
            ParseError::new(
                Span::new(at, at + score.len()),
                format!("task score `{}` is not a number", score.trim()),
            )
            .with_help("scores are whole numbers, usually 1 to 5")
        })?;
        let mut indices = Vec::new();
        for actor in actors.unwrap_or("").split(',') {
            let actor = sanitize(&decode_entities(actor.trim()));
            if actor.is_empty() {
                continue;
            }
            let index = journey
                .actors
                .iter()
                .position(|a| *a == actor)
                .unwrap_or_else(|| {
                    journey.actors.push(actor.clone());
                    journey.actors.len() - 1
                });
            if !indices.contains(&index) {
                indices.push(index);
            }
        }
        if journey.sections.is_empty() {
            journey.sections.push(JourneySection::default());
        }
        if let Some(section) = journey.sections.last_mut() {
            section.tasks.push(Task {
                name: parse_label(name, false),
                score,
                actors: indices,
                span,
            });
        }
    }
    Ok(journey)
}

fn keyword<'a>(line: &'a str, word: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(word)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

#[cfg(feature = "layout")]
fn wrap(label: &Label, max: f64, metrics: &Metrics<'_>) -> Label {
    let mut out = Label::default();
    for line in label.plain_lines() {
        let mut current = String::new();
        for word in line.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if !current.is_empty() && metrics.text_width(&candidate) > max {
                out.lines.push(Label::plain(&current).lines.remove(0));
                current = word.to_string();
            } else {
                current = candidate;
            }
        }
        out.lines.push(Label::plain(&current).lines.remove(0));
    }
    out
}

#[cfg(feature = "layout")]
fn series(index: usize) -> u8 {
    u8::try_from(index % 12).unwrap_or(0)
}

#[cfg(feature = "layout")]
/// Lay out a user journey.
#[must_use]
#[allow(clippy::too_many_lines)] // Legend, headers, faces, tasks, axis.
pub fn layout(journey: &Journey, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    let cells = metrics.is_cells();
    let pad_x = 2.0f64.mul_add(metrics.border, metrics.pick(20.0, 2.0));
    let pad_y = 2.0f64.mul_add(metrics.border, metrics.pick(16.0, 0.0));
    let gap = metrics.pick(10.0, 1.0);
    let max_text = metrics.pick(130.0, 16.0);
    let mut items = Vec::new();

    // Legend.
    let legend_row = metrics.pick(24.0, 1.0);
    let legend_w = journey
        .actors
        .iter()
        .map(|a| metrics.text_width(a))
        .fold(0.0, f64::max)
        + metrics.pick(40.0, 4.0);
    let mut y = 0.0;
    let mut tasks: Vec<(usize, &Task, Label, f64)> = Vec::new();
    for (section_index, section) in journey.sections.iter().enumerate() {
        for task in &section.tasks {
            let name = wrap(&task.name, max_text, metrics);
            let mut width = (metrics.label_size(&name).0 + pad_x).max(metrics.pick(150.0, 9.0));
            if cells {
                #[allow(clippy::cast_precision_loss)] // Actor counts are small.
                let dots = (task.actors.len() as f64).mul_add(2.0, 1.0);
                width = width.max(dots + 2.0);
                if width.rem_euclid(2.0) < 0.5 {
                    width += 1.0;
                }
            }
            tasks.push((section_index, task, name, width));
        }
    }
    let left = if journey.actors.is_empty() {
        0.0
    } else {
        legend_w + metrics.pick(20.0, 2.0)
    };
    let mut xs = Vec::new();
    let mut x = left;
    for task in &tasks {
        xs.push(x);
        x += task.3 + gap;
    }
    let right = (x - gap).max(left);
    if let Some(title) = &journey.title {
        let label = Label::plain(title);
        let (_, h) = metrics.label_size(&label);
        items.push(Item::Text(TextItem {
            pos: Point::new(
                if cells {
                    (right / 2.0).floor() + 0.5
                } else {
                    right / 2.0
                },
                h / 2.0,
            ),
            anchor: Anchor::Middle,
            label,
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        y += h + metrics.pick(20.0, 1.0);
    }
    for (index, actor) in journey.actors.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)] // Actor counts are small.
        let row = (index as f64).mul_add(legend_row, y + legend_row / 2.0);
        items.push(Item::Circle(CircleItem {
            center: Point::new(metrics.pick(10.0, 0.0), if cells { row - 0.5 } else { row }),
            radius: 7.0,
            role: Role::Series(series(index + 3)),
            style: Style::default(),
            label: None,
        }));
        items.push(Item::Text(TextItem {
            pos: Point::new(metrics.pick(24.0, 2.0), row),
            anchor: Anchor::Start,
            label: Label::plain(actor),
            role: Role::Text,
            scale: 1.0,
            ..TextItem::default()
        }));
    }
    #[allow(clippy::cast_precision_loss)] // Actor counts are small.
    let legend_bottom = (journey.actors.len() as f64).mul_add(legend_row, y);

    // Section headers.
    let has_sections = journey.sections.iter().any(|s| s.title.is_some());
    if has_sections {
        let header_h = journey
            .sections
            .iter()
            .filter_map(|s| s.title.as_ref())
            .map(|t| metrics.label_size(t).1)
            .fold(0.0, f64::max)
            + pad_y;
        for (index, section) in journey.sections.iter().enumerate() {
            let members: Vec<usize> = (0..tasks.len()).filter(|&t| tasks[t].0 == index).collect();
            let (Some(&first), Some(&last), Some(title)) =
                (members.first(), members.last(), section.title.as_ref())
            else {
                continue;
            };
            let x0 = xs[first];
            let x1 = xs[last] + tasks[last].3;
            items.push(Item::Node(NodeItem {
                id: format!("section-{index}"),
                shape: NodeShape::Rect,
                rect: Rect::new(x0, y, x1 - x0, header_h),
                label: wrap(title, x1 - x0 - pad_x, metrics),
                role: Role::Series(series(index)),
                ..NodeItem::default()
            }));
        }
        y += header_h + metrics.pick(20.0, 1.0);
    }

    // Faces: score 5 on the top level, 1 on the bottom.
    let level_h = metrics.pick(32.0, 1.0);
    let face_top = y + metrics.pick(18.0, 0.0);
    let levels = 5.0;
    let task_top = f64::mul_add(levels, level_h, face_top) + metrics.pick(20.0, 1.0);
    let task_h = tasks
        .iter()
        .map(|t| metrics.label_size(&t.2).1)
        .fold(0.0, f64::max)
        + pad_y
        + if cells { 1.0 } else { 16.0 };
    for (index, (section_index, task, name, width)) in tasks.iter().enumerate() {
        let x0 = xs[index];
        let center = if cells {
            x0 + ((width - 1.0) / 2.0).floor()
        } else {
            x0 + width / 2.0
        };
        let level = task.score.clamp(1, 5);
        #[allow(clippy::cast_precision_loss)] // Scores are clamped to 1..=5.
        let face_y = (5.0 - level as f64).mul_add(level_h, face_top);
        items.push(Item::Line(LineItem {
            from: Point::new(center, face_y + metrics.pick(16.0, 1.0)),
            to: Point::new(center, task_top),
            line: LineKind::Dotted,
            role: Role::Lifeline,
            style: Style::default(),
        }));
        let rect = Rect::new(x0, task_top, *width, task_h);
        items.push(Item::Node(NodeItem {
            id: format!("task-{index}"),
            shape: NodeShape::Rect,
            rect,
            label: name.clone(),
            role: Role::Series(series(*section_index)),
            ..NodeItem::default()
        }));
        face(&mut items, center, face_y, task.score, cells);
        // Actor dots along the top of the task.
        for (slot, &actor) in task.actors.iter().enumerate() {
            #[allow(clippy::cast_precision_loss)] // Actor counts are small.
            let offset = slot as f64;
            let center = if cells {
                Point::new(x0 + 2.0f64.mul_add(offset, 2.0), task_top + task_h - 1.5)
            } else {
                Point::new(offset.mul_add(16.0, x0 + 12.0), task_top + 10.0)
            };
            items.push(Item::Circle(CircleItem {
                center,
                radius: 6.0,
                role: Role::Series(series(actor + 3)),
                style: Style::default(),
                label: None,
            }));
        }
    }
    let bottom = task_top + task_h + metrics.pick(24.0, 1.0);
    if !tasks.is_empty() {
        items.push(Item::Edge(EdgeItem {
            id: "axis".into(),
            points: vec![
                Point::new(left, bottom),
                Point::new(right + metrics.pick(20.0, 2.0), bottom),
            ],
            line: LineKind::Solid,
            end: Marker::Arrow,
            role: Role::Edge,
            ..EdgeItem::default()
        }));
    }
    let pad = metrics.diagram_pad;
    let mut scene = Scene {
        width: right + metrics.pick(24.0, 3.0),
        height: bottom.max(legend_bottom) + metrics.pick(4.0, 1.0),
        units: metrics.units,
        items,
        ..Scene::default()
    };
    scene.translate(pad, pad);
    scene.width = 2.0f64.mul_add(pad, scene.width);
    scene.height = 2.0f64.mul_add(pad, scene.height);
    scene
}

#[cfg(feature = "layout")]
/// A face for `score` centred at (`x`, `y`): happy (≥ 4), neutral (3) or sad (≤ 2).
fn face(items: &mut Vec<Item>, x: f64, y: f64, score: i64, cells: bool) {
    if cells {
        let glyph = match score {
            s if s >= 4 => "☺",
            3 => "◦",
            _ => "☹",
        };
        items.push(Item::Text(TextItem {
            pos: Point::new(x, y + 0.5),
            anchor: Anchor::Start,
            label: Label::plain(&format!("{glyph}{score}")),
            role: Role::Text,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        return;
    }
    let r = 15.0;
    let center = Point::new(x, y);
    items.push(Item::Circle(CircleItem {
        center,
        radius: r,
        role: Role::Note,
        style: Style::default(),
        label: None,
    }));
    for dx in [-5.0, 5.0] {
        items.push(Item::Circle(CircleItem {
            center: Point::new(x + dx, y - 4.0),
            radius: 1.8,
            role: Role::Terminal,
            style: Style::default(),
            label: None,
        }));
    }
    let mouth = match score {
        s if s >= 4 => vec![
            Point::new(x - 7.0, y + 4.0),
            Point::new(x, y + 9.0),
            Point::new(x + 7.0, y + 4.0),
        ],
        3 => vec![Point::new(x - 7.0, y + 6.0), Point::new(x + 7.0, y + 6.0)],
        _ => vec![
            Point::new(x - 7.0, y + 9.0),
            Point::new(x, y + 4.0),
            Point::new(x + 7.0, y + 9.0),
        ],
    };
    items.push(Item::Polyline(PolylineItem {
        points: mouth,
        role: Role::Edge,
        line: LineKind::Solid,
    }));
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub fn element_count(journey: &Journey) -> usize {
    journey
        .sections
        .iter()
        .map(|s| 1 + s.tasks.len())
        .sum::<usize>()
        + journey.actors.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    #[test]
    fn tasks_scores_and_actors() {
        let j = parse(
            &preprocess("journey\n  title My working day\n  section Go to work\n    Make tea: 5: Me\n    Do work: 1: Me, Cat\n  section Go home\n    Sit down: 3: Me\n").unwrap(),
        )
        .unwrap();
        assert_eq!(j.title.as_deref(), Some("My working day"));
        assert_eq!(j.actors, vec!["Me", "Cat"]);
        assert_eq!(j.sections[0].tasks[1].actors, vec![0, 1]);
        assert_eq!(j.sections[1].tasks[0].score, 3);
    }

    #[test]
    fn errors() {
        assert!(
            parse(&preprocess("journey\n  Make tea\n").unwrap())
                .unwrap_err()
                .message
                .contains("expected a task")
        );
        assert!(
            parse(&preprocess("journey\n  Make tea: high: Me\n").unwrap())
                .unwrap_err()
                .message
                .contains("not a number")
        );
    }

    #[cfg(feature = "layout")]
    #[test]
    fn higher_scores_sit_higher() {
        let j = parse(&preprocess("journey\n  A: 5: Me\n  B: 1: Me\n").unwrap()).unwrap();
        let scene = layout(&j, &Config::default(), &Metrics::pixels());
        let faces: Vec<f64> = scene
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Circle(c) if c.role == Role::Note => Some(c.center.y),
                _ => None,
            })
            .collect();
        assert_eq!(faces.len(), 2);
        assert!(faces[0] < faces[1]);
    }
}
