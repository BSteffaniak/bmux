//! Pure-Rust Mermaid: parsing to typed data, plus opt-in layout and rendering backends.
//!
//! - [`parse`] (always available) runs shared preprocessing ([`source`]: front matter,
//!   `%%{init}%%` directives, comments, accessibility statements, type detection) and the
//!   diagram's own hand-written parser, producing a typed AST ([`Diagram`]) with source spans
//!   and [`ParseError`]s that point at the problem. [`ParsedDiagram::graph`] gives the
//!   diagram-neutral [`graph::Graph`] of graph-shaped diagrams.
//! - Feature `layout`: `ParsedDiagram::layout` turns the AST into a backend-neutral
//!   `scene::Scene` using owned algorithms (layered Sugiyama layout for graphs, linear layout
//!   for sequences, axis / chart layout for the rest). Text is measured through
//!   [`text::TextMeasurer`], so the same layout serves pixels and terminal cells.
//! - Features `svg` and `cells`: `render::svg::render_svg` and `render::cells::render_cells`
//!   draw a scene; `render_svg`, `render_cells` and `render_text` do all of it in one call.
//! - Feature `arrange`: `arrange::arrange_graph` lays a [`graph::Graph`] out with
//!   `bmux_arrange`. Feature `plane`: `plane::MermaidPlane` turns it into
//!   `bmux_tui_components` plane input.
//!
//! There is no JavaScript, WASM, or third-party code. Untrusted input is safe: text is
//! sanitized (no control characters or escape sequences reach a terminal), SVG output is
//! escaped, links are limited to safe schemes, and CSS that could inject or load resources is
//! dropped.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

#[cfg(feature = "arrange")]
pub mod arrange;
pub mod config;
pub mod diagrams;
pub mod error;
#[cfg(feature = "layout")]
pub mod geometry;
pub mod graph;
#[cfg(feature = "layout")]
pub mod layout;
pub mod model;
mod parse_util;
#[cfg(feature = "plane")]
pub mod plane;
#[cfg(feature = "layout")]
pub mod render;
#[cfg(feature = "layout")]
pub mod scene;
pub mod source;
pub mod style;
pub mod text;
pub mod theme;

pub use config::Config;
pub use error::{ParseError, Span};
#[cfg(feature = "layout")]
pub use layout::Metrics;
#[cfg(feature = "cells")]
pub use render::cells::{CellGrid, CellOptions};
#[cfg(feature = "svg")]
pub use render::svg::SvgOptions;
#[cfg(feature = "layout")]
pub use scene::Scene;
pub use source::{Accessibility, DiagramKind};
pub use theme::Theme;

/// A parsed diagram's AST.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Diagram {
    /// `flowchart` / `graph`.
    Flowchart(diagrams::flowchart::Flowchart),
    /// `sequenceDiagram`.
    Sequence(diagrams::sequence::SequenceDiagram),
    /// `classDiagram`.
    Class(diagrams::class::ClassDiagram),
    /// `stateDiagram` / `stateDiagram-v2`.
    State(diagrams::state::StateDiagram),
    /// `erDiagram`.
    Er(diagrams::er::ErDiagram),
    /// `gantt`.
    Gantt(diagrams::gantt::Gantt),
    /// `pie`.
    Pie(diagrams::pie::Pie),
    /// `mindmap`.
    Mindmap(diagrams::mindmap::Mindmap),
    /// `timeline`.
    Timeline(diagrams::timeline::Timeline),
    /// `gitGraph`.
    GitGraph(diagrams::gitgraph::GitGraph),
    /// `journey`.
    Journey(diagrams::journey::Journey),
    /// `quadrantChart`.
    Quadrant(diagrams::quadrant::QuadrantChart),
    /// `xychart-beta`.
    XyChart(diagrams::xychart::XyChart),
    /// `requirementDiagram`.
    Requirement(diagrams::requirement::RequirementDiagram),
    /// `C4Context` / `C4Container` / `C4Component` / `C4Dynamic` / `C4Deployment`.
    C4(diagrams::c4::C4Diagram),
    /// `sankey-beta` / `sankey`.
    Sankey(diagrams::sankey::Sankey),
    /// `block-beta` / `block`.
    Block(diagrams::block::BlockDiagram),
    /// `packet-beta` / `packet`.
    Packet(diagrams::packet::Packet),
    /// `kanban`.
    Kanban(diagrams::kanban::Kanban),
    /// `architecture-beta` / `architecture`.
    Architecture(diagrams::architecture::Architecture),
    /// `radar-beta` / `radar`.
    Radar(diagrams::radar::Radar),
    /// `treemap-beta` / `treemap`.
    Treemap(diagrams::treemap::Treemap),
}

impl Diagram {
    /// The diagram type.
    #[must_use]
    pub const fn kind(&self) -> DiagramKind {
        match self {
            Self::Flowchart(_) => DiagramKind::Flowchart,
            Self::Sequence(_) => DiagramKind::Sequence,
            Self::Class(_) => DiagramKind::Class,
            Self::State(_) => DiagramKind::State,
            Self::Er(_) => DiagramKind::Er,
            Self::Gantt(_) => DiagramKind::Gantt,
            Self::Pie(_) => DiagramKind::Pie,
            Self::Mindmap(_) => DiagramKind::Mindmap,
            Self::Timeline(_) => DiagramKind::Timeline,
            Self::GitGraph(_) => DiagramKind::GitGraph,
            Self::Journey(_) => DiagramKind::Journey,
            Self::Quadrant(_) => DiagramKind::Quadrant,
            Self::XyChart(_) => DiagramKind::XyChart,
            Self::Requirement(_) => DiagramKind::Requirement,
            Self::C4(_) => DiagramKind::C4,
            Self::Sankey(_) => DiagramKind::Sankey,
            Self::Block(_) => DiagramKind::Block,
            Self::Packet(_) => DiagramKind::Packet,
            Self::Kanban(_) => DiagramKind::Kanban,
            Self::Architecture(_) => DiagramKind::Architecture,
            Self::Radar(_) => DiagramKind::Radar,
            Self::Treemap(_) => DiagramKind::Treemap,
        }
    }

    /// Number of laid-out elements (nodes, edges, messages, tasks, ...), for resource limits.
    #[must_use]
    pub fn element_count(&self) -> usize {
        match self {
            Self::Flowchart(d) => diagrams::flowchart::element_count(d),
            Self::Sequence(d) => diagrams::sequence::element_count(d),
            Self::Class(d) => diagrams::class::element_count(d),
            Self::State(d) => diagrams::state::element_count(d),
            Self::Er(d) => diagrams::er::element_count(d),
            Self::Gantt(d) => diagrams::gantt::element_count(d),
            Self::Pie(d) => diagrams::pie::element_count(d),
            Self::Mindmap(d) => diagrams::mindmap::element_count(d),
            Self::Timeline(d) => diagrams::timeline::element_count(d),
            Self::GitGraph(d) => diagrams::gitgraph::element_count(d),
            Self::Journey(d) => diagrams::journey::element_count(d),
            Self::Quadrant(d) => diagrams::quadrant::element_count(d),
            Self::XyChart(d) => diagrams::xychart::element_count(d),
            Self::Requirement(d) => diagrams::requirement::element_count(d),
            Self::C4(d) => diagrams::c4::element_count(d),
            Self::Sankey(d) => diagrams::sankey::element_count(d),
            Self::Block(d) => diagrams::block::element_count(d),
            Self::Packet(d) => diagrams::packet::element_count(d),
            Self::Kanban(d) => diagrams::kanban::element_count(d),
            Self::Architecture(d) => diagrams::architecture::element_count(d),
            Self::Radar(d) => diagrams::radar::element_count(d),
            Self::Treemap(d) => diagrams::treemap::element_count(d),
        }
    }

    #[cfg(feature = "layout")]
    fn layout(&self, config: &Config, metrics: &Metrics<'_>) -> Scene {
        match self {
            Self::Flowchart(d) => diagrams::flowchart::layout(d, config, metrics),
            Self::Sequence(d) => diagrams::sequence::layout(d, config, metrics),
            Self::Class(d) => diagrams::class::layout(d, config, metrics),
            Self::State(d) => diagrams::state::layout(d, config, metrics),
            Self::Er(d) => diagrams::er::layout(d, config, metrics),
            Self::Gantt(d) => diagrams::gantt::layout(d, config, metrics),
            Self::Pie(d) => diagrams::pie::layout(d, config, metrics),
            Self::Mindmap(d) => diagrams::mindmap::layout(d, config, metrics),
            Self::Timeline(d) => diagrams::timeline::layout(d, config, metrics),
            Self::GitGraph(d) => diagrams::gitgraph::layout(d, config, metrics),
            Self::Journey(d) => diagrams::journey::layout(d, config, metrics),
            Self::Quadrant(d) => diagrams::quadrant::layout(d, config, metrics),
            Self::XyChart(d) => diagrams::xychart::layout(d, config, metrics),
            Self::Requirement(d) => diagrams::requirement::layout(d, config, metrics),
            Self::C4(d) => diagrams::c4::layout(d, config, metrics),
            Self::Sankey(d) => diagrams::sankey::layout(d, config, metrics),
            Self::Block(d) => diagrams::block::layout(d, config, metrics),
            Self::Packet(d) => diagrams::packet::layout(d, config, metrics),
            Self::Kanban(d) => diagrams::kanban::layout(d, config, metrics),
            Self::Architecture(d) => diagrams::architecture::layout(d, config, metrics),
            Self::Radar(d) => diagrams::radar::layout(d, config, metrics),
            Self::Treemap(d) => diagrams::treemap::layout(d, config, metrics),
        }
    }
}

/// A parsed diagram with its configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedDiagram {
    /// The AST.
    pub diagram: Diagram,
    /// Merged configuration (front matter and directives).
    pub config: Config,
    /// Accessibility metadata.
    pub accessibility: Accessibility,
}

/// Caller-supplied inputs to parsing that a deterministic parser cannot discover itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ParseOptions {
    /// Today, in milliseconds since 1970-01-01 UTC. Gantt charts draw their today line here
    /// and start an undated first task on this day. When `None`, the `gantt.today`
    /// configuration value is used if present; no clock is ever read.
    pub today: Option<i64>,
}

/// Parse Mermaid source.
///
/// # Errors
/// Returns a [`ParseError`] with line, column, a snippet and usually a hint.
pub fn parse(source: &str) -> Result<ParsedDiagram, ParseError> {
    parse_with(source, &ParseOptions::default())
}

/// Parse Mermaid source with caller-supplied [`ParseOptions`].
///
/// # Errors
/// Returns a [`ParseError`] with line, column, a snippet and usually a hint.
pub fn parse_with(source: &str, options: &ParseOptions) -> Result<ParsedDiagram, ParseError> {
    let mut pre = source::preprocess(source)?;
    if options.today.is_some() {
        pre.config.today_ms = options.today;
    }
    let locate = |error: ParseError| error.locate(source);
    let diagram = match pre.kind {
        DiagramKind::Flowchart => {
            Diagram::Flowchart(diagrams::flowchart::parse(&pre).map_err(locate)?)
        }
        DiagramKind::Sequence => {
            Diagram::Sequence(diagrams::sequence::parse(&pre).map_err(locate)?)
        }
        DiagramKind::Class => Diagram::Class(diagrams::class::parse(&pre).map_err(locate)?),
        DiagramKind::State => Diagram::State(diagrams::state::parse(&pre).map_err(locate)?),
        DiagramKind::Er => Diagram::Er(diagrams::er::parse(&pre).map_err(locate)?),
        DiagramKind::Gantt => Diagram::Gantt(diagrams::gantt::parse(&pre).map_err(locate)?),
        DiagramKind::Pie => Diagram::Pie(diagrams::pie::parse(&pre).map_err(locate)?),
        DiagramKind::Mindmap => Diagram::Mindmap(diagrams::mindmap::parse(&pre).map_err(locate)?),
        DiagramKind::Timeline => {
            Diagram::Timeline(diagrams::timeline::parse(&pre).map_err(locate)?)
        }
        DiagramKind::GitGraph => {
            Diagram::GitGraph(diagrams::gitgraph::parse(&pre).map_err(locate)?)
        }
        DiagramKind::Journey => Diagram::Journey(diagrams::journey::parse(&pre).map_err(locate)?),
        DiagramKind::Quadrant => {
            Diagram::Quadrant(diagrams::quadrant::parse(&pre).map_err(locate)?)
        }
        DiagramKind::XyChart => Diagram::XyChart(diagrams::xychart::parse(&pre).map_err(locate)?),
        DiagramKind::Requirement => {
            Diagram::Requirement(diagrams::requirement::parse(&pre).map_err(locate)?)
        }
        DiagramKind::C4 => Diagram::C4(diagrams::c4::parse(&pre).map_err(locate)?),
        DiagramKind::Sankey => Diagram::Sankey(diagrams::sankey::parse(&pre).map_err(locate)?),
        DiagramKind::Block => Diagram::Block(diagrams::block::parse(&pre).map_err(locate)?),
        DiagramKind::Packet => Diagram::Packet(diagrams::packet::parse(&pre).map_err(locate)?),
        DiagramKind::Kanban => Diagram::Kanban(diagrams::kanban::parse(&pre).map_err(locate)?),
        DiagramKind::Architecture => {
            Diagram::Architecture(diagrams::architecture::parse(&pre).map_err(locate)?)
        }
        DiagramKind::Radar => Diagram::Radar(diagrams::radar::parse(&pre).map_err(locate)?),
        DiagramKind::Treemap => Diagram::Treemap(diagrams::treemap::parse(&pre).map_err(locate)?),
    };
    Ok(ParsedDiagram {
        diagram,
        config: pre.config,
        accessibility: pre.accessibility,
    })
}

impl ParsedDiagram {
    /// Lay the diagram out with the given metrics.
    #[cfg(feature = "layout")]
    #[must_use]
    pub fn layout(&self, metrics: &Metrics<'_>) -> Scene {
        let mut metrics = *metrics;
        if !metrics.is_cells() {
            if let Some(size) = self.config.font_size {
                metrics.font_size = size.clamp(6.0, 64.0);
            }
            if let Some(spacing) = self.config.node_spacing {
                metrics.node_sep_x = spacing;
                metrics.node_sep_y = spacing;
            }
            if let Some(spacing) = self.config.rank_spacing {
                metrics.rank_sep_x = spacing;
                metrics.rank_sep_y = spacing;
            }
            if let Some(pad) = self.config.diagram_padding {
                metrics.diagram_pad = pad;
            }
        }
        let mut scene = self.diagram.layout(&self.config, &metrics);
        scene.title = self
            .accessibility
            .title
            .clone()
            .or_else(|| self.config.title.clone());
        scene
            .description
            .clone_from(&self.accessibility.description);
        add_title(&mut scene, self.config.title.as_deref(), &metrics);
        scene
    }

    /// The diagram-neutral [`graph::Graph`] of a graph-shaped diagram (flowchart, class,
    /// state, ER, mindmap, gitGraph and the other node / edge types), with the title and
    /// accessibility metadata filled in; `None` for sequence, gantt, chart and other
    /// non-graph diagrams.
    #[must_use]
    pub fn graph(&self) -> Option<graph::Graph> {
        let mut graph = match &self.diagram {
            Diagram::Flowchart(d) => graph::Graph::from(d),
            Diagram::Class(d) => graph::Graph::from(d),
            Diagram::State(d) => graph::Graph::from(d),
            Diagram::Er(d) => graph::Graph::from(d),
            Diagram::Mindmap(d) => graph::Graph::from(d),
            Diagram::GitGraph(d) => graph::Graph::from(d),
            Diagram::Requirement(d) => graph::Graph::from(d),
            Diagram::C4(d) => graph::Graph::from(d),
            Diagram::Architecture(d) => graph::Graph::from(d),
            Diagram::Block(d) => graph::Graph::from(d),
            Diagram::Kanban(d) => graph::Graph::from(d),
            Diagram::Sankey(d) => graph::Graph::from(d),
            _ => return None,
        };
        graph.title = self.config.title.clone().or(graph.title);
        graph.accessibility = self.accessibility.clone();
        graph.curve = self.config.curve;
        Some(graph)
    }

    /// The theme the configuration selects.
    #[must_use]
    pub fn theme(&self) -> Theme {
        Theme::from_config(&self.config)
    }

    /// Render to SVG with default pixel metrics.
    #[cfg(feature = "svg")]
    #[must_use]
    pub fn to_svg(&self, options: &SvgOptions) -> String {
        render::svg::render_svg(&self.layout(&Metrics::pixels()), &self.theme(), options)
    }

    /// Render to a cell grid with default cell metrics.
    #[cfg(feature = "cells")]
    #[must_use]
    pub fn to_cells(&self, options: &CellOptions) -> CellGrid {
        render::cells::render_cells(&self.layout(&Metrics::cells()), &self.theme(), options)
    }
}

/// Add a front-matter title above the diagram.
#[cfg(feature = "layout")]
fn add_title(scene: &mut Scene, title: Option<&str>, metrics: &Metrics<'_>) {
    let Some(title) = title.filter(|t| !t.trim().is_empty()) else {
        return;
    };
    let label = text::Label::plain(title);
    let (w, h) = metrics.label_size(&label);
    let gap = metrics.pick(10.0, 1.0);
    let shift = h + gap;
    scene.translate(0.0, shift);
    scene.height += shift;
    scene.width = scene.width.max(2.0f64.mul_add(metrics.diagram_pad, w));
    let x = if metrics.is_cells() {
        ((scene.width - w) / 2.0).floor() + w / 2.0
    } else {
        scene.width / 2.0
    };
    scene.items.push(scene::Item::Text(scene::TextItem {
        pos: scene::Point::new(x, metrics.diagram_pad + h / 2.0),
        anchor: scene::Anchor::Middle,
        label,
        role: scene::Role::Title,
        scale: 1.0,
        bold: true,
        ..scene::TextItem::default()
    }));
}

/// Parse, lay out, and render to SVG.
#[cfg(feature = "svg")]
///
/// # Errors
/// Returns parse errors.
pub fn render_svg(source: &str, options: &SvgOptions) -> Result<String, ParseError> {
    Ok(parse(source)?.to_svg(options))
}

/// Parse, lay out, and render to a cell grid.
#[cfg(feature = "cells")]
///
/// # Errors
/// Returns parse errors.
pub fn render_cells(source: &str, options: &CellOptions) -> Result<CellGrid, ParseError> {
    Ok(parse(source)?.to_cells(options))
}

/// Parse, lay out, and render to plain text (box drawing).
#[cfg(feature = "cells")]
///
/// # Errors
/// Returns parse errors.
pub fn render_text(source: &str) -> Result<String, ParseError> {
    Ok(render_cells(source, &CellOptions::default())?.to_text())
}
