//! Mermaid graphs as `bmux_tui_components` planes (feature `plane`).
//!
//! [`MermaidPlane`] arranges any graph-shaped diagram's [`Graph`] with `bmux_arrange`
//! (through [`crate::arrange`]) and converts it into the inputs of the plane component: an
//! [`ArrangedPlane`] (item rectangles, routed connectors and zones), and from it plane items
//! labelled with the nodes' text, connectors inked from `linkStyle` or the theme's line colour,
//! and zones for the diagram's groups. A TUI paints them with
//! [`bmux_tui_components::plane::Plane`] and gets a pannable, zoomable, foldable view of the
//! diagram, with Mermaid's classes, styles and theme deciding the colours.
//!
//! Folding a group (a subgraph, namespace, composite state, boundary, ...) re-arranges the
//! graph with the group drawn as one item; [`MermaidPlane::set_folded`] keeps the other items
//! where they were.
//!
//! ```
//! use bmux_mermaid::plane::MermaidPlane;
//!
//! let parsed = bmux_mermaid::parse("flowchart LR\n  subgraph s [Stage]\n    a --> b\n  end\n  b --> c").unwrap();
//! let plane = MermaidPlane::from_parsed(&parsed).unwrap();
//! let items = plane.items();
//! assert_eq!(items.len(), 3);
//! assert_eq!(plane.zones().len(), 1);
//! assert_eq!(plane.connectors().len(), 2);
//! ```

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use bmux_arrange::Hints;
use bmux_tui::style::{Color, Style as TuiStyle};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::plane::{
    ArrangedConnector, ArrangedPlane, CardInterior, Connector, ConnectorInk, ItemId, PlaneItem,
    PlaneItems, PlaneOptions, Zone,
};

use crate::ParsedDiagram;
use crate::arrange::{ArrangeOptions, GraphArrangement, arrange_graph, arrange_graph_with};
use crate::graph::{Graph, LineKind, NodeData, NodeKind};
use crate::model::Role;
use crate::style::{Rgb, Style};
use crate::text::CellMeasurer;
use crate::theme::Theme;

/// A graph diagram arranged as a plane.
#[derive(Debug, Clone)]
pub struct MermaidPlane {
    /// The diagram's semantic graph.
    pub graph: Graph,
    /// Colours for roles without an explicit style.
    pub theme: Theme,
    /// Arrangement options (gaps, padding, folded groups).
    pub options: ArrangeOptions,
    /// The arrangement and its mapping back to graph ids.
    pub arranged: GraphArrangement,
    /// The plane's items, connectors and zones.
    pub plane: ArrangedPlane<usize, String>,
}

/// The plane item id of graph node `node`.
#[must_use]
pub fn item_id(node: usize) -> ItemId {
    ItemId(u64::try_from(node).unwrap_or(u64::MAX))
}

const fn tui_color(rgb: Rgb) -> Color {
    Color::Rgb(rgb.r, rgb.g, rgb.b)
}

const fn ink_color(rgb: Rgb) -> bmux_color::Rgb {
    bmux_color::Rgb::new(rgb.r, rgb.g, rgb.b)
}

impl MermaidPlane {
    /// Arrange `graph` in terminal cells with `options`, coloured by `theme`.
    #[must_use]
    pub fn new(graph: Graph, theme: Theme, options: ArrangeOptions) -> Self {
        let arranged = arrange_graph(&graph, &CellMeasurer, &options);
        let plane = Self::plane_of(&arranged, &options);
        Self {
            graph,
            theme,
            options,
            arranged,
            plane,
        }
    }

    /// The plane of a parsed diagram, with its theme and default cell options; `None` for
    /// diagrams that are not graphs (sequence, gantt, charts, ...).
    #[must_use]
    pub fn from_parsed(parsed: &ParsedDiagram) -> Option<Self> {
        Some(Self::new(
            parsed.graph()?,
            parsed.theme(),
            ArrangeOptions::plane(),
        ))
    }

    fn plane_of(
        arranged: &GraphArrangement,
        options: &ArrangeOptions,
    ) -> ArrangedPlane<usize, String> {
        let mut plane =
            ArrangedPlane::from_arrangement(&arranged.arrangement, |node| item_id(*node));
        plane.zone_config.bridge_gap = options.options.layer_gap;
        plane
    }

    /// Fold the groups with these ids (and unfold the others), re-arranging close to the
    /// current arrangement so unaffected items stay put.
    pub fn set_folded(&mut self, folded: BTreeSet<String>) {
        self.options.folded = folded;
        let hints = Hints::from_previous(&self.arranged.arrangement);
        let arranged = arrange_graph_with(&self.graph, &CellMeasurer, &self.options, &hints);
        self.plane = Self::plane_of(&arranged, &self.options);
        self.arranged = arranged;
    }

    /// The graph node an item stands for (a folded group's item stands for its first member).
    #[must_use]
    pub fn node_of(&self, item: ItemId) -> Option<usize> {
        self.plane.placement(item).map(|placed| placed.id)
    }

    /// The id of the group an item stands for, when it is a folded group.
    #[must_use]
    pub fn folded_group(&self, item: ItemId) -> Option<&str> {
        self.plane
            .fold(item)
            .and_then(|fold| fold.zone.last())
            .map(String::as_str)
    }

    const fn node_role(kind: NodeKind) -> Role {
        match kind {
            NodeKind::Note => Role::Note,
            NodeKind::Start | NodeKind::End | NodeKind::Junction => Role::Terminal,
            NodeKind::Person => Role::Actor,
            _ => Role::Node,
        }
    }

    /// Plane items: every placement labelled with its node's text (or its group's title
    /// when folded), toned by the node's `stroke` / `fill` style or the theme.
    #[must_use]
    pub fn items(&self) -> BTreeMap<ItemId, PlaneItem<'_>> {
        let mut items = self.plane.items(|placed| {
            if placed.folded
                && let Some(group) = self.folded_group(placed.item)
                && let Some(index) = self.graph.group_index(group)
            {
                return Cow::Owned(self.graph.groups[index].label.to_plain());
            }
            self.graph
                .nodes
                .get(placed.id)
                .map_or(Cow::Borrowed(""), |node| Cow::Owned(node.label.to_plain()))
        });
        for (item, plane_item) in &mut items {
            let Some(node) = self.node_of(*item).and_then(|n| self.graph.nodes.get(n)) else {
                continue;
            };
            let colors = self.theme.role(Self::node_role(node.kind));
            let tone = node
                .style
                .stroke()
                .or_else(|| node.style.fill())
                .unwrap_or(colors.stroke);
            plane_item.tone = tui_color(tone);
            if node.label.lines.len() > 1 {
                plane_item.expanded_label = Some(Cow::Owned(node.label.plain_lines().join(" ")));
            }
        }
        items
    }

    /// The plane's item source: [`Self::items`] plus card interiors that show each node's
    /// label and typed data (class members, ER attributes, fields), in the theme's text colour
    /// or the node's `color` style. Paint it with [`bmux_tui_components::plane::Plane::new`].
    #[must_use]
    pub fn item_source(&self) -> MermaidItems<'_> {
        MermaidItems {
            plane: self,
            items: self.items(),
        }
    }

    /// The text lines a node's card shows.
    #[must_use]
    pub fn card_text(&self, node: usize) -> Vec<String> {
        let Some(node) = self.graph.nodes.get(node) else {
            return Vec::new();
        };
        let mut lines = node.label.plain_lines();
        match &node.data {
            NodeData::Class {
                annotations,
                members,
                ..
            } => {
                lines.splice(0..0, annotations.iter().map(|a| format!("«{a}»")));
                lines.extend(members.iter().map(|m| {
                    m.visibility
                        .map_or_else(|| m.text.clone(), |v| format!("{v}{}", m.text))
                }));
            }
            NodeData::Entity { attributes } => lines.extend(attributes.iter().map(|a| {
                format!("{} {} {}", a.kind, a.name, a.keys.join(","))
                    .trim_end()
                    .to_owned()
            })),
            NodeData::State { descriptions } => lines.extend(descriptions.iter().cloned()),
            NodeData::Fields(fields) => {
                lines.extend(fields.iter().map(|(key, value)| format!("{key}: {value}")));
            }
            _ => {}
        }
        lines
    }

    fn edge_ink(&self, style: &Style, line: LineKind) -> ConnectorInk {
        let color = style
            .stroke()
            .unwrap_or_else(|| self.theme.role(Role::Edge).stroke);
        let priority = match line {
            LineKind::Thick => 2,
            LineKind::Invisible => 0,
            LineKind::Solid | LineKind::Dotted => 1,
        };
        ConnectorInk::new(priority, ink_color(color))
    }

    /// The graph edge drawn by a routed connector (the first, when it merges several).
    fn edge_of(&self, route: &ArrangedConnector) -> Option<&crate::graph::Edge> {
        let from = self.node_of(route.from)?;
        let to = self.node_of(route.to)?;
        let position = self.arranged.arrangement.connectors.iter().position(|c| {
            self.arranged.node(c.from) == Some(from) && self.arranged.node(c.to) == Some(to)
        })?;
        let index = *self.arranged.edges_of(position).first()?;
        self.graph.edges.get(index)
    }

    /// Connectors along every routed link, inked from the edge it draws (`linkStyle`
    /// stroke, else the theme's line colour; thick edges drawn on top).
    #[must_use]
    pub fn connectors(&self) -> Vec<Connector<'_>> {
        self.plane.connectors(|route| {
            self.edge_of(route).map_or_else(
                || self.edge_ink(&Style::default(), LineKind::Solid),
                |edge| self.edge_ink(&edge.style, edge.line),
            )
        })
    }

    /// Zones for the diagram's groups, labelled with their titles (or ids).
    #[must_use]
    pub fn zones(&self) -> Vec<Zone<'_>> {
        self.plane.zones(|zone| {
            let label = zone
                .path
                .last()
                .and_then(|id| self.graph.group_index(id))
                .map(|g| self.graph.groups[g].label.to_plain())
                .filter(|label| !label.is_empty())
                .or_else(|| zone.path.last().cloned())
                .unwrap_or_default();
            Cow::Owned(label)
        })
    }

    /// Plane options flowing as the arrangement does.
    #[must_use]
    pub const fn options(&self) -> PlaneOptions {
        self.plane.options()
    }
}

/// A [`MermaidPlane`]'s items as a [`PlaneItems`] source, with card interiors.
#[derive(Debug, Clone)]
pub struct MermaidItems<'a> {
    plane: &'a MermaidPlane,
    items: BTreeMap<ItemId, PlaneItem<'a>>,
}

impl PlaneItems for MermaidItems<'_> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        self.items.get(&id).cloned()
    }

    fn card_lines(&self, id: ItemId, interior: &CardInterior) -> Vec<Line> {
        let Some(node) = self.plane.node_of(id) else {
            return Vec::new();
        };
        let lines = if self.plane.folded_group(id).is_some() {
            self.items
                .get(&id)
                .map(|item| vec![item.label.to_string()])
                .unwrap_or_default()
        } else {
            self.plane.card_text(node)
        };
        let text = self.plane.graph.nodes.get(node).map_or_else(
            || self.plane.theme.text,
            |n| {
                n.style
                    .color()
                    .unwrap_or_else(|| self.plane.theme.role(MermaidPlane::node_role(n.kind)).text)
            },
        );
        let style = TuiStyle::new().fg(tui_color(text)).bg(interior.background);
        lines
            .into_iter()
            .take(usize::from(interior.rows))
            .map(|line| Line::from_spans(vec![Span::styled(line, style)]))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::Rect;
    use bmux_tui::paint::PaintCx;
    use bmux_tui_components::plane::{Plane, PlaneState, PlaneStyles};
    use bmux_tui_components::theme::ComponentTheme;

    use super::*;

    fn paint(plane: &MermaidPlane) -> String {
        let items = plane.item_source();
        let connectors = plane.connectors();
        let zones = plane.zones();
        let area = Rect::new(0, 0, 100, 30);
        let mut state = PlaneState::default();
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        Plane::new(
            &items,
            &plane.plane.index,
            PlaneStyles::from(ComponentTheme::opaque_dark()),
        )
        .connectors(&connectors)
        .zones(&zones)
        .options(plane.options())
        .frame_initially(None)
        .paint(&mut PaintCx::new(&mut frame), &mut state, area);
        drop(frame);
        (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .filter_map(|(x, y)| buffer.get(bmux_tui::geometry::Point::new(x, y)))
            .map(|cell| cell.symbol.as_str().to_owned())
            .collect()
    }

    #[test]
    fn a_flowchart_paints_as_a_plane_with_styled_items_and_zones() {
        let parsed = crate::parse(
            "flowchart LR\n  subgraph ingest [Ingest]\n    raw[Raw data] --> clean[Cleaned]\n  end\n  clean --> report[Report]\n  classDef hot stroke:#ff0000\n  class report hot",
        )
        .unwrap();
        let plane = MermaidPlane::from_parsed(&parsed).unwrap();
        let items = plane.items();
        let report = plane.graph.node_index("report").unwrap();
        assert_eq!(items[&item_id(report)].label, "Report");
        assert_eq!(items[&item_id(report)].tone, Color::Rgb(255, 0, 0));
        assert_eq!(plane.zones()[0].label, "Ingest");
        let text = paint(&plane);
        assert!(text.contains("Report"), "{text}");
        assert!(text.contains("Raw data"), "{text}");
    }

    #[test]
    fn folding_a_group_draws_it_as_one_item_and_keeps_the_rest() {
        let parsed = crate::parse(
            "flowchart LR\n  subgraph s [Stage]\n    a --> b\n  end\n  b --> c\n  c --> d",
        )
        .unwrap();
        let mut plane = MermaidPlane::from_parsed(&parsed).unwrap();
        assert_eq!(plane.items().len(), 4);
        plane.set_folded(BTreeSet::from(["s".to_owned()]));
        let items = plane.items();
        assert_eq!(items.len(), 3);
        let folded = items
            .values()
            .find(|item| item.emphasis.folded)
            .expect("the folded group");
        assert_eq!(folded.label, "Stage");
        assert_eq!(plane.folded_group(folded.id), Some("s"));
        assert!(paint(&plane).contains("Stage"));
    }

    #[test]
    fn non_graph_diagrams_have_no_plane() {
        let parsed = crate::parse("pie\n  \"a\" : 1").unwrap();
        assert!(MermaidPlane::from_parsed(&parsed).is_none());
    }

    const ARROWS: [char; 4] = ['⠗', '⡤', '⠺', '⠓'];

    /// `text`'s arrowheads: how many of each of [`ARROWS`].
    fn arrowheads(text: &str) -> [usize; 4] {
        ARROWS.map(|arrow| text.matches(arrow).count())
    }

    #[test]
    fn bottom_to_top_and_right_to_left_flowcharts_point_arrowheads_against_the_axis() {
        use bmux_tui_components::plane::ConnectorFlow;
        for (source, flow, counts) in [
            (
                "flowchart BT\n  a[Alpha] --> b[Beta]\n  b --> c[Gamma]",
                ConnectorFlow::BottomToTop,
                [0, 0, 0, 2],
            ),
            (
                "flowchart RL\n  a[Alpha] --> b[Beta]\n  b --> c[Gamma]",
                ConnectorFlow::RightToLeft,
                [0, 0, 2, 0],
            ),
        ] {
            let plane = MermaidPlane::from_parsed(&crate::parse(source).unwrap()).unwrap();
            assert_eq!(plane.options().flow, flow);
            let rect = |id: &str| {
                plane
                    .plane
                    .index
                    .rect(item_id(plane.graph.node_index(id).unwrap()))
                    .unwrap()
            };
            let (a, c) = (rect("a"), rect("c"));
            if flow == ConnectorFlow::BottomToTop {
                assert!(c.bottom() <= a.y, "{a:?} {c:?}");
            } else {
                assert!(c.right() <= a.x, "{a:?} {c:?}");
            }
            let text = paint(&plane);
            assert_eq!(arrowheads(&text), counts, "{source}\n{text}");
            assert!(text.contains("Gam"), "{text}");
        }
    }

    #[test]
    fn a_subgraph_with_its_own_direction_draws_its_connectors_in_it() {
        use bmux_tui_components::plane::ConnectorFlow;
        let parsed = crate::parse(
            "flowchart LR\n  subgraph s [Stage]\n    direction TB\n    a[Alpha] --> b[Beta]\n  end\n  c[Gamma] --> d[Delta]",
        )
        .unwrap();
        let plane = MermaidPlane::from_parsed(&parsed).unwrap();
        assert!(plane.options.group_directions);
        assert_eq!(plane.options().flow, ConnectorFlow::LeftToRight);
        let zones = plane.zones();
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].flow, Some(ConnectorFlow::TopToBottom));
        let node = |id: &str| item_id(plane.graph.node_index(id).unwrap());
        let flows: Vec<_> = plane
            .plane
            .routes()
            .iter()
            .map(|route| (route.from, route.flow))
            .collect();
        assert!(flows.contains(&(node("a"), Some(ConnectorFlow::TopToBottom))));
        assert!(flows.contains(&(node("c"), None)));
        let connectors = plane.connectors();
        assert!(
            connectors
                .iter()
                .any(|c| c.flow == Some(ConnectorFlow::TopToBottom))
        );
        let (a, b) = (
            plane.plane.index.rect(node("a")).unwrap(),
            plane.plane.index.rect(node("b")).unwrap(),
        );
        assert!(
            a.bottom() <= b.y,
            "the group runs top to bottom: {a:?} {b:?}"
        );
        // One downward arrowhead inside the group, one rightward outside it.
        let text = paint(&plane);
        assert_eq!(arrowheads(&text), [1, 1, 0, 0], "{text}");
    }
}
