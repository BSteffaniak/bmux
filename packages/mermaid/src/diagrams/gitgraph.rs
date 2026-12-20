//! `gitGraph`: commits, branches, checkouts, merges and cherry-picks, laid out as lanes
//! (one per branch) with commits in sequence along the time axis.

use std::collections::BTreeMap;

use crate::config::ConfigValue;
#[cfg(feature = "layout")]
use crate::config::{Config, CurveStyle};
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::layout::graph::finish_scene;
#[cfg(feature = "layout")]
use crate::model::{LineKind, Marker, Role};
use crate::parse_util::Cursor;
#[cfg(feature = "layout")]
use crate::scene::{
    Anchor, CircleItem, EdgeItem, Item, LineItem, Point, Rect, RectItem, Scene, TextItem,
};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::Label;

/// Commit rendering type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CommitType {
    /// A filled circle.
    #[default]
    Normal,
    /// A crossed circle (`REVERSE`).
    Reverse,
    /// A filled square (`HIGHLIGHT`).
    Highlight,
}

/// What a commit is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitKind {
    /// `commit`.
    Commit,
    /// `merge <branch>`: second parent is the merged branch's head.
    Merge {
        /// Merged branch.
        branch: String,
    },
    /// `cherry-pick id: "x"`.
    CherryPick {
        /// Picked commit id.
        source: String,
    },
}

/// A commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// Id (user-given or generated).
    pub id: String,
    /// Whether the id was given by the user.
    pub custom_id: bool,
    /// Branch the commit is on.
    pub branch: String,
    /// Parents (first parent first).
    pub parents: Vec<String>,
    /// Tag.
    pub tag: Option<String>,
    /// Type.
    pub kind_type: CommitType,
    /// Commit / merge / cherry-pick.
    pub kind: CommitKind,
    /// Source span.
    pub span: Span,
}

/// A branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    /// Name.
    pub name: String,
    /// `order:` (lane position).
    pub order: Option<i64>,
    /// Declaration index.
    pub index: usize,
}

/// Orientation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GitOrientation {
    /// Left to right (default).
    #[default]
    LeftRight,
    /// Top to bottom.
    TopBottom,
    /// Bottom to top.
    BottomTop,
}

/// A parsed gitGraph.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitGraph {
    /// Orientation.
    pub orientation: GitOrientation,
    /// Commits in order.
    pub commits: Vec<Commit>,
    /// Branches.
    pub branches: Vec<Branch>,
}

fn generated_id(n: usize) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in n.to_le_bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
    }
    format!("{n}-{:07x}", hash & 0x0fff_ffff)
}

fn attributes(cursor: &mut Cursor<'_>) -> ParseResult<BTreeMap<String, (String, Span)>> {
    let mut out = BTreeMap::new();
    loop {
        cursor.skip_spaces();
        if cursor.at_line_end() {
            return Ok(out);
        }
        let start = cursor.pos;
        let key = cursor
            .take_while(|c| c.is_alphanumeric() || c == '_' || c == '-')
            .to_string();
        if key.is_empty() {
            return Err(cursor.error("expected an attribute such as id:, tag:, type: or order:"));
        }
        cursor.skip_spaces();
        if !cursor.eat(":") {
            return Err(cursor.error(format!("expected `:` after `{key}`")));
        }
        cursor.skip_spaces();
        let value = if cursor.peek() == Some('"') {
            cursor.bump();
            let value = cursor.take_while(|c| c != '"' && c != '\n').to_string();
            if !cursor.eat("\"") {
                return Err(ParseError::new(
                    Span::new(start, cursor.pos),
                    "unterminated string",
                ));
            }
            value
        } else {
            cursor.take_while(|c| !c.is_whitespace()).to_string()
        };
        out.insert(
            key,
            (crate::text::sanitize(&value), Span::new(start, cursor.pos)),
        );
    }
}

/// Parse a gitGraph.
///
/// # Errors
/// Returns errors for unknown statements, unknown branches, duplicate branches, merging a
/// branch into itself, and unknown cherry-pick sources.
#[allow(clippy::too_many_lines)] // One arm per statement.
pub fn parse(pre: &Preprocessed) -> ParseResult<GitGraph> {
    let src = pre.body.as_str();
    let mut cursor = Cursor::new(src, pre.keyword_span.end);
    let mut graph = GitGraph::default();
    let main = pre
        .config
        .raw
        .get("gitGraph")
        .and_then(|g| g.get("mainBranchName"))
        .and_then(ConfigValue::as_string)
        .unwrap_or_else(|| "main".to_string());
    let main_order = pre
        .config
        .raw
        .get("gitGraph")
        .and_then(|g| g.get("mainBranchOrder"))
        .and_then(ConfigValue::as_f64);
    #[allow(clippy::cast_possible_truncation)] // Orders are small integers.
    graph.branches.push(Branch {
        name: main.clone(),
        order: main_order.map(|o| o as i64),
        index: 0,
    });
    cursor.skip_spaces();
    let header = cursor
        .take_while(|c| c != '\n')
        .trim()
        .trim_end_matches(':')
        .to_string();
    graph.orientation = match header.as_str() {
        "" | "LR" => GitOrientation::LeftRight,
        "TB" => GitOrientation::TopBottom,
        "BT" => GitOrientation::BottomTop,
        other => {
            return Err(ParseError::new(
                pre.keyword_span,
                format!("unknown gitGraph orientation `{other}`"),
            )
            .with_help("use LR:, TB: or BT:"));
        }
    };
    let mut current = main.clone();
    let mut heads: BTreeMap<String, Option<String>> = BTreeMap::new();
    heads.insert(main, None);
    loop {
        while matches!(cursor.peek(), Some(c) if c.is_whitespace() || c == ';') {
            cursor.bump();
        }
        if cursor.eof() {
            break;
        }
        let start = cursor.pos;
        let word = cursor
            .take_while(|c| c.is_alphanumeric() || c == '-' || c == '_')
            .to_string();
        let span = Span::new(start, cursor.pos);
        match word.as_str() {
            "commit" => {
                let attrs = attributes(&mut cursor)?;
                let id = attrs.get("id").map(|(v, _)| v.clone());
                let kind_type = commit_type(attrs.get("type"))?;
                let parent = heads.get(&current).cloned().flatten();
                let commit = Commit {
                    custom_id: id.is_some(),
                    id: id.unwrap_or_else(|| generated_id(graph.commits.len())),
                    branch: current.clone(),
                    parents: parent.into_iter().collect(),
                    tag: attrs.get("tag").map(|(v, _)| v.clone()),
                    kind_type,
                    kind: CommitKind::Commit,
                    span,
                };
                heads.insert(current.clone(), Some(commit.id.clone()));
                graph.commits.push(commit);
            }
            "branch" => {
                cursor.skip_spaces();
                let name_start = cursor.pos;
                let name = branch_name(&mut cursor);
                if name.is_empty() {
                    return Err(cursor.error("expected a branch name"));
                }
                if heads.contains_key(&name) {
                    return Err(ParseError::new(
                        Span::new(name_start, cursor.pos),
                        format!("branch `{name}` already exists"),
                    )
                    .with_help("use `checkout` to switch to an existing branch"));
                }
                let attrs = attributes(&mut cursor)?;
                let order = attrs.get("order").and_then(|(v, _)| v.parse::<i64>().ok());
                let head = heads.get(&current).cloned().flatten();
                heads.insert(name.clone(), head);
                graph.branches.push(Branch {
                    name: name.clone(),
                    order,
                    index: graph.branches.len(),
                });
                current = name;
            }
            "checkout" | "switch" => {
                cursor.skip_spaces();
                let name_start = cursor.pos;
                let name = branch_name(&mut cursor);
                if !heads.contains_key(&name) {
                    return Err(ParseError::new(
                        Span::new(name_start, cursor.pos.max(name_start + 1)),
                        format!("branch `{name}` does not exist"),
                    )
                    .with_help("create it first with `branch <name>`"));
                }
                current = name;
            }
            "merge" => {
                cursor.skip_spaces();
                let name_start = cursor.pos;
                let name = branch_name(&mut cursor);
                let name_span = Span::new(name_start, cursor.pos.max(name_start + 1));
                if !heads.contains_key(&name) {
                    return Err(ParseError::new(
                        name_span,
                        format!("branch `{name}` does not exist"),
                    ));
                }
                if name == current {
                    return Err(ParseError::new(
                        name_span,
                        "cannot merge a branch into itself",
                    ));
                }
                let attrs = attributes(&mut cursor)?;
                let Some(other) = heads.get(&name).cloned().flatten() else {
                    return Err(ParseError::new(
                        name_span,
                        format!("branch `{name}` has no commits to merge"),
                    ));
                };
                if heads.get(&current).cloned().flatten().as_deref() == Some(other.as_str()) {
                    return Err(ParseError::new(
                        name_span,
                        format!("branch `{name}` has nothing new to merge"),
                    ));
                }
                let id = attrs.get("id").map(|(v, _)| v.clone());
                let parent = heads.get(&current).cloned().flatten();
                let commit = Commit {
                    custom_id: id.is_some(),
                    id: id.unwrap_or_else(|| generated_id(graph.commits.len())),
                    branch: current.clone(),
                    parents: parent.into_iter().chain(std::iter::once(other)).collect(),
                    tag: attrs.get("tag").map(|(v, _)| v.clone()),
                    kind_type: commit_type(attrs.get("type"))?,
                    kind: CommitKind::Merge { branch: name },
                    span,
                };
                heads.insert(current.clone(), Some(commit.id.clone()));
                graph.commits.push(commit);
            }
            "cherry-pick" => {
                let attrs = attributes(&mut cursor)?;
                let Some((source, source_span)) = attrs.get("id").cloned() else {
                    return Err(ParseError::new(span, "cherry-pick needs `id: \"...\"`"));
                };
                let Some(picked) = graph.commits.iter().find(|c| c.id == source) else {
                    return Err(ParseError::new(
                        source_span,
                        format!("commit `{source}` does not exist"),
                    ));
                };
                if picked.branch == current {
                    return Err(ParseError::new(
                        source_span,
                        "cannot cherry-pick a commit from the current branch",
                    ));
                }
                let parent = heads.get(&current).cloned().flatten();
                let commit = Commit {
                    custom_id: false,
                    id: generated_id(graph.commits.len()),
                    branch: current.clone(),
                    parents: parent.into_iter().collect(),
                    tag: Some(
                        attrs
                            .get("tag")
                            .map_or_else(|| format!("cherry-pick:{source}"), |(v, _)| v.clone()),
                    ),
                    kind_type: CommitType::Normal,
                    kind: CommitKind::CherryPick { source },
                    span,
                };
                heads.insert(current.clone(), Some(commit.id.clone()));
                graph.commits.push(commit);
            }
            "" => return Err(cursor.error("unexpected character")),
            other => {
                return Err(
                    ParseError::new(span, format!("unknown gitGraph statement `{other}`"))
                        .with_help("use commit, branch, checkout, switch, merge or cherry-pick"),
                );
            }
        }
        cursor.skip_spaces();
        if !cursor.at_line_end() && cursor.peek() != Some(';') {
            return Err(cursor.error("unexpected text"));
        }
    }
    Ok(graph)
}

fn branch_name(cursor: &mut Cursor<'_>) -> String {
    if cursor.peek() == Some('"') {
        cursor.bump();
        let name = cursor.take_while(|c| c != '"' && c != '\n').to_string();
        cursor.eat("\"");
        return name;
    }
    cursor
        .take_while(|c| !c.is_whitespace() && c != ';')
        .to_string()
}

fn commit_type(value: Option<&(String, Span)>) -> ParseResult<CommitType> {
    Ok(match value.map(|(v, s)| (v.as_str(), *s)) {
        None | Some(("NORMAL", _)) => CommitType::Normal,
        Some(("REVERSE", _)) => CommitType::Reverse,
        Some(("HIGHLIGHT", _)) => CommitType::Highlight,
        Some((other, span)) => {
            return Err(
                ParseError::new(span, format!("unknown commit type `{other}`"))
                    .with_help("use NORMAL, REVERSE or HIGHLIGHT"),
            );
        }
    })
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(diagram: &GitGraph) -> usize {
    diagram.commits.len() * 2 + diagram.branches.len()
}

#[cfg(feature = "layout")]
/// Lay out a gitGraph.
#[must_use]
#[allow(clippy::too_many_lines)] // Lanes, connections, commits, labels.
pub fn layout(diagram: &GitGraph, config: &Config, metrics: &Metrics<'_>) -> Scene {
    let cells = metrics.is_cells();
    let options = config.raw.get("gitGraph");
    let flag = |name: &str| {
        options
            .and_then(|o| o.get(name))
            .and_then(ConfigValue::as_bool)
    };
    let show_branches = flag("showBranches").unwrap_or(true);
    let show_labels = flag("showCommitLabel").unwrap_or(true);
    let parallel = flag("parallelCommits").unwrap_or(false);
    // Lane order: explicit order first (stable), then declaration order.
    let mut lanes: Vec<&Branch> = diagram.branches.iter().collect();
    lanes.sort_by_key(|b| {
        (
            b.order
                .unwrap_or_else(|| i64::try_from(b.index).unwrap_or(0)),
            b.index,
        )
    });
    let lane_of: BTreeMap<&str, usize> = lanes
        .iter()
        .enumerate()
        .map(|(i, b)| (b.name.as_str(), i))
        .collect();
    let vertical = diagram.orientation != GitOrientation::LeftRight;
    // Positions along the time axis.
    let mut step_of: BTreeMap<&str, usize> = BTreeMap::new();
    let mut steps = Vec::with_capacity(diagram.commits.len());
    for (index, commit) in diagram.commits.iter().enumerate() {
        let step = if parallel {
            commit
                .parents
                .iter()
                .filter_map(|p| step_of.get(p.as_str()))
                .max()
                .map_or(0, |s| s + 1)
        } else {
            index
        };
        step_of.insert(commit.id.as_str(), step);
        steps.push(step);
    }
    let label_width = |commit: &Commit| -> f64 {
        if cells && !commit.custom_id {
            0.0
        } else {
            metrics.text_width(&commit.id)
        }
    };
    let branch_label_width = lanes
        .iter()
        .map(|b| metrics.text_width(&b.name))
        .fold(0.0, f64::max);
    let lane_gap = metrics.pick(
        50.0,
        if vertical {
            (branch_label_width + 3.0).max(6.0)
        } else {
            3.0
        },
    );
    let commit_gap = if cells {
        let widest = diagram.commits.iter().map(label_width).fold(0.0, f64::max);
        if vertical {
            3.0
        } else {
            (widest + 2.0).max(5.0)
        }
    } else {
        50.0
    };
    let label_area = match (show_branches, vertical, cells) {
        (false, _, _) => 0.0,
        (true, true, true) => 2.0,
        (true, true, false) => 40.0,
        (true, false, _) => branch_label_width + metrics.pick(30.0, 3.0),
    };
    let any_tags = diagram.commits.iter().any(|c| c.tag.is_some());
    let tag_room = metrics.pick(30.0, if any_tags && !vertical { 1.0 } else { 0.0 });
    #[allow(clippy::cast_precision_loss)] // Step and lane counts are small.
    let position = |step: usize, lane: usize| -> Point {
        let along = commit_gap.mul_add(step as f64 + 0.5, label_area);
        let across = lane_gap.mul_add(lane as f64 + 0.5, tag_room);
        let p = if vertical {
            Point::new(across, along)
        } else {
            Point::new(along, across)
        };
        if cells {
            Point::new(p.x.floor(), p.y.floor())
        } else {
            p
        }
    };
    let max_step = steps.iter().copied().max().unwrap_or(0);
    let mut scene = Scene {
        units: metrics.units,
        ..Scene::default()
    };
    // Lanes.
    for (lane, branch) in lanes.iter().enumerate() {
        let role = Role::Series(u8::try_from(lane % 12).unwrap_or(0));
        let start = position(0, lane);
        let end = position(max_step, lane);
        let (from, to) = if vertical {
            (Point::new(start.x, label_area), end)
        } else {
            (Point::new(label_area, start.y), end)
        };
        if !cells {
            scene.items.push(Item::Line(LineItem {
                from,
                to,
                line: LineKind::Dotted,
                role: Role::Grid,
                ..LineItem::default()
            }));
        }
        if show_branches {
            let text = Label::plain(&branch.name);
            let (w, h) = metrics.label_size(&text);
            let center = if vertical {
                Point::new(start.x, label_area / 2.0)
            } else {
                Point::new(label_area / 2.0, start.y)
            };
            if !cells {
                scene.items.push(Item::Rect(RectItem {
                    rect: Rect::centered(center, w + 12.0, h + 4.0),
                    radius: 4.0,
                    role,
                    ..RectItem::default()
                }));
            }
            let pos = if cells && !vertical {
                Point::new(0.0, center.y + 0.5)
            } else if cells {
                Point::new(center.x + 0.5, 0.5)
            } else {
                center
            };
            scene.items.push(Item::Text(TextItem {
                pos,
                anchor: if cells && !vertical {
                    Anchor::Start
                } else {
                    Anchor::Middle
                },
                label: text,
                role: if cells { Role::Text } else { role },
                scale: 1.0,
                bold: true,
                ..TextItem::default()
            }));
        }
    }
    // Connections.
    let index_of: BTreeMap<&str, usize> = diagram
        .commits
        .iter()
        .enumerate()
        .map(|(i, c)| (c.id.as_str(), i))
        .collect();
    for (index, commit) in diagram.commits.iter().enumerate() {
        let to_lane = lane_of.get(commit.branch.as_str()).copied().unwrap_or(0);
        let to = position(steps[index], to_lane);
        for parent in &commit.parents {
            let Some(&p) = index_of.get(parent.as_str()) else {
                continue;
            };
            let from_lane = lane_of
                .get(diagram.commits[p].branch.as_str())
                .copied()
                .unwrap_or(0);
            let from = position(steps[p], from_lane);
            let role = Role::Series(u8::try_from(from_lane.max(to_lane) % 12).unwrap_or(0));
            let points = if from_lane == to_lane {
                vec![from, to]
            } else if vertical {
                // Branch off: leave sideways, then run along the new lane.
                let turn = if to_lane > from_lane {
                    Point::new(to.x, from.y)
                } else {
                    Point::new(from.x, to.y)
                };
                vec![from, turn, to]
            } else {
                let turn = if to_lane > from_lane {
                    Point::new(from.x, to.y)
                } else {
                    Point::new(to.x, from.y)
                };
                vec![from, turn, to]
            };
            let mut style = Style::default();
            style.props.insert("stroke-width".into(), "3".into());
            scene.items.push(Item::Edge(EdgeItem {
                id: format!("{parent}->{}", commit.id),
                points,
                curve: CurveStyle::Linear,
                line: LineKind::Solid,
                start: Marker::None,
                end: Marker::None,
                role,
                style,
                vertical,
                ..EdgeItem::default()
            }));
        }
    }
    // Commits and labels.
    for (index, commit) in diagram.commits.iter().enumerate() {
        let lane = lane_of.get(commit.branch.as_str()).copied().unwrap_or(0);
        let center = position(steps[index], lane);
        let role = Role::Series(u8::try_from(lane % 12).unwrap_or(0));
        let merge = matches!(commit.kind, CommitKind::Merge { .. });
        if cells {
            let symbol = match (commit.kind_type, merge) {
                (CommitType::Highlight, _) => "■",
                (CommitType::Reverse, _) => "⊗",
                (_, true) => "◉",
                _ => "●",
            };
            scene.items.push(Item::Text(TextItem {
                pos: Point::new(center.x, center.y + 0.5),
                anchor: Anchor::Start,
                label: Label::plain(symbol),
                role,
                scale: 1.0,
                ..TextItem::default()
            }));
        } else if commit.kind_type == CommitType::Highlight {
            scene.items.push(Item::Rect(RectItem {
                rect: Rect::centered(center, 18.0, 18.0),
                role,
                ..RectItem::default()
            }));
        } else {
            let mut style = Style::default();
            if merge || commit.kind_type == CommitType::Reverse {
                style.props.insert("stroke-width".into(), "4".into());
            }
            scene.items.push(Item::Circle(CircleItem {
                center,
                radius: if merge { 9.0 } else { 10.0 },
                role,
                style,
                label: None,
            }));
            if commit.kind_type == CommitType::Reverse {
                for (a, b) in [((-5.0, -5.0), (5.0, 5.0)), ((-5.0, 5.0), (5.0, -5.0))] {
                    scene.items.push(Item::Line(LineItem {
                        from: Point::new(center.x + a.0, center.y + a.1),
                        to: Point::new(center.x + b.0, center.y + b.1),
                        role: Role::Text,
                        ..LineItem::default()
                    }));
                }
            }
        }
        if show_labels && label_width(commit) > 0.0 {
            let (pos, anchor) = if vertical {
                (
                    Point::new(
                        center.x + metrics.pick(16.0, 2.0),
                        center.y + metrics.pick(0.0, 0.5),
                    ),
                    Anchor::Start,
                )
            } else {
                (
                    Point::new(
                        center.x + metrics.pick(0.0, 0.5),
                        center.y + metrics.pick(26.0, 1.5),
                    ),
                    Anchor::Middle,
                )
            };
            scene.items.push(Item::Text(TextItem {
                pos,
                anchor,
                label: Label::plain(&commit.id),
                role: Role::MutedText,
                scale: if cells { 1.0 } else { 0.75 },
                ..TextItem::default()
            }));
        }
        if let Some(tag) = &commit.tag {
            let text = Label::plain(&if cells {
                format!("[{tag}]")
            } else {
                tag.clone()
            });
            let (w, h) = metrics.label_size(&text);
            let pos = if vertical {
                Point::new(
                    center.x - metrics.pick(16.0, 2.0) - w / 2.0,
                    center.y + metrics.pick(0.0, 0.5),
                )
            } else {
                Point::new(
                    center.x + metrics.pick(0.0, 0.5),
                    center.y - metrics.pick(24.0, 0.5),
                )
            };
            if !cells {
                scene.items.push(Item::Rect(RectItem {
                    rect: Rect::centered(pos, w.mul_add(0.8, 10.0), h.mul_add(0.8, 2.0)),
                    radius: 2.0,
                    role: Role::Note,
                    ..RectItem::default()
                }));
            }
            scene.items.push(Item::Text(TextItem {
                pos,
                anchor: Anchor::Middle,
                label: text,
                role: Role::Text,
                scale: if cells { 1.0 } else { 0.8 },
                ..TextItem::default()
            }));
        }
    }
    // Text items do not carry their extent; size the canvas explicitly.
    let end = position(max_step, lanes.len().saturating_sub(1));
    let widest = diagram.commits.iter().map(label_width).fold(0.0, f64::max);
    if vertical {
        scene.width = end.x + lane_gap / 2.0 + metrics.pick(16.0, 2.0) + widest;
        scene.height = end.y + commit_gap / 2.0;
    } else {
        scene.width = end.x + commit_gap / 2.0 + widest / 2.0;
        scene.height = end.y + lane_gap / 2.0 + metrics.pick(30.0, 1.0);
    }
    if let Some(bounds) = scene.bounds() {
        scene.width = scene.width.max(bounds.right());
        scene.height = scene.height.max(bounds.bottom());
    }
    if diagram.orientation == GitOrientation::BottomTop {
        mirror_vertically(&mut scene, cells);
    }
    let (w, h) = (scene.width, scene.height);
    finish_scene(&mut scene, metrics.diagram_pad);
    scene.width = scene.width.max(2.0f64.mul_add(metrics.diagram_pad, w));
    scene.height = scene.height.max(2.0f64.mul_add(metrics.diagram_pad, h));
    scene
}

#[cfg(feature = "layout")]
/// Flip a scene top to bottom (cell scenes: points are cell indexes, text centres are
/// half-way into their row).
fn mirror_vertically(scene: &mut Scene, cells: bool) {
    let height = scene.height.ceil();
    let point = |p: &mut Point| {
        p.y = if cells {
            height - 1.0 - p.y
        } else {
            height - p.y
        }
    };
    let centre = |y: &mut f64| *y = height - *y;
    for item in &mut scene.items {
        match item {
            Item::Line(line) => {
                point(&mut line.from);
                point(&mut line.to);
            }
            Item::Edge(edge) => edge.points.iter_mut().for_each(point),
            Item::Text(text) => centre(&mut text.pos.y),
            Item::Circle(circle) => centre(&mut circle.center.y),
            Item::Rect(rect) => rect.rect.y = height - rect.rect.y - rect.rect.height,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn graph(source: &str) -> ParseResult<GitGraph> {
        parse(&preprocess(source).unwrap())
    }

    #[test]
    fn branches_merges_and_cherry_picks() {
        let g = graph("gitGraph\n  commit id: \"A\"\n  branch develop\n  commit id: \"B\" tag: \"v1\"\n  checkout main\n  commit type: HIGHLIGHT\n  merge develop\n  branch feature order: 1\n  cherry-pick id: \"B\"\n").unwrap();
        assert_eq!(g.branches.len(), 3);
        assert_eq!(g.commits.len(), 5);
        assert_eq!(g.commits[1].parents, vec!["A"]);
        assert_eq!(g.commits[3].parents.len(), 2);
        assert_eq!(g.commits[2].kind_type, CommitType::Highlight);
        assert!(matches!(g.commits[4].kind, CommitKind::CherryPick { .. }));
        assert_eq!(g.branches[2].order, Some(1));
    }

    #[test]
    fn errors() {
        assert!(
            graph("gitGraph\n  checkout nope\n")
                .unwrap_err()
                .message
                .contains("does not exist")
        );
        assert!(
            graph("gitGraph\n  commit\n  merge main\n")
                .unwrap_err()
                .message
                .contains("itself")
        );
        assert!(
            graph("gitGraph\n  commit\n  branch main\n")
                .unwrap_err()
                .message
                .contains("already exists")
        );
        assert!(
            graph("gitGraph\n  commit type: WEIRD\n")
                .unwrap_err()
                .message
                .contains("commit type")
        );
        assert!(
            graph("gitGraph\n  rebase\n")
                .unwrap_err()
                .message
                .contains("unknown")
        );
    }
}
