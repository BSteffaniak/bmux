//! Planes from `bmux_arrange` arrangements (feature `plane-arrange`).
//!
//! [`ArrangedPlane::arrange`] runs [`bmux_arrange::arrange`] over an [`Input`] and converts the
//! result in one call: every placement becomes an item rectangle in a [`PlaneIndex`] (world units
//! are the arrangement's), every routed link a connector between the rectangles of its ends,
//! and every region a [`Zone`]. The arrangement's direction becomes the connectors'
//! [`ConnectorFlow`] and its layer gap the zones' bridge gap ([`ArrangedPlane::options`]), so a
//! plane drawn with those options follows the arrangement. [`ArrangedPlane::from_arrangement`]
//! converts an arrangement made elsewhere.
//!
//! The caller keeps its own identities: a function maps each arrangement id to the plane's
//! [`ItemId`] (a folded zone is placed at its first member's id, and [`ArrangedItem::folded`]
//! says so). Labels, tones, emphasis and inks stay the caller's: [`ArrangedPlane::items`] builds
//! the [`PlaneItem`]s with a label function (degree and the folded flag filled in), and
//! [`ArrangedPlane::connectors`] and [`ArrangedPlane::zones`] borrow the converted routes and
//! spans with an ink and a label function.
//!
//! ```
//! use bmux_arrange::{Input, Item};
//! use bmux_tui_components::plane::{ArrangedPlane, ConnectorInk, ItemId};
//!
//! let mut input: Input<u64, &str> = Input::default();
//! input.items.push(Item::new(1, 30.0, 4.0).in_zones(vec!["ingest"]));
//! input.items.push(Item::new(2, 30.0, 4.0).in_zones(vec!["serve"]));
//! input.links.push((1, 2));
//!
//! let plane = ArrangedPlane::arrange(&input, |id| ItemId(*id));
//! let items = plane.items(|item| format!("item {}", item.id).into());
//! let connectors = plane.connectors(|_| ConnectorInk::new(1, bmux_color::Rgb::new(90, 90, 110)));
//! let zones = plane.zones(|zone| zone.path.join(" / ").into());
//! assert_eq!((items.len(), connectors.len(), zones.len()), (2, 1, 2));
//! assert_eq!(plane.index.rect(ItemId(2)).map(|r| r.x), Some(44.0));
//! ```

use std::borrow::Cow;
use std::collections::BTreeMap;

use bmux_arrange::{Arrangement, Direction, Input};

use super::connectors::{
    Connector, ConnectorFlow, ConnectorInk, ConnectorRoute, ConnectorSource, ItemBounds,
};
use super::geometry::{ItemId, WorldBounds, WorldRect};
use super::index::PlaneIndex;
use super::items::PlaneItem;
use super::paint::PlaneOptions;
use super::zones::{Zone, ZoneConfig};

/// A placement of an arrangement, as a plane item.
#[derive(Debug, Clone, PartialEq)]
pub struct ArrangedItem<Id> {
    /// The arrangement's id (for a folded zone, its first member's).
    pub id: Id,
    /// The plane's id for it.
    pub item: ItemId,
    /// Its rectangle in world coordinates.
    pub rect: WorldRect,
    /// Its layer within its component.
    pub layer: usize,
    /// It stands for a folded zone.
    pub folded: bool,
    /// Connectors into and out of it.
    pub degree: usize,
}

/// A routed link of an arrangement, as a plane connector's route.
#[derive(Debug, Clone, PartialEq)]
pub struct ArrangedConnector {
    /// The upstream item.
    pub from: ItemId,
    /// The downstream item.
    pub to: ItemId,
    /// The route (see [`Connector::points`]).
    pub points: Vec<(f64, f64)>,
    /// The upstream item's rectangle.
    pub source: ItemBounds,
    /// The downstream item's rectangle.
    pub target: ItemBounds,
    /// World bounds of the route and both items, worked out by [`Self::new`].
    bounds: WorldBounds,
}

impl ArrangedConnector {
    /// The route along `points` from `from` (at `source`) to `to` (at `target`), with its world
    /// bounds worked out once.
    #[must_use]
    pub fn new(
        from: ItemId,
        to: ItemId,
        points: Vec<(f64, f64)>,
        source: ItemBounds,
        target: ItemBounds,
    ) -> Self {
        let bounds = ConnectorRoute {
            points: &points,
            source,
            target,
        }
        .bounds();
        Self {
            from,
            to,
            points,
            source,
            target,
            bounds,
        }
    }

    /// World bounds of the route and both items ([`ConnectorRoute::bounds`]) as they were
    /// when the connector was made ([`ConnectorSource::bounds`] of
    /// [`ArrangedPlane::connector_source`]). They are not updated when [`Self::points`],
    /// [`Self::source`] or [`Self::target`] change afterwards: make the connector again with
    /// [`Self::new`] instead of editing those.
    #[must_use]
    pub const fn bounds(&self) -> WorldBounds {
        self.bounds
    }
}

/// The largest width and the largest height among `routes`' targets.
fn target_extent(routes: &[ArrangedConnector]) -> (f64, f64) {
    routes.iter().fold((0.0, 0.0), |(width, height), route| {
        (
            width.max(route.target.width),
            height.max(route.target.height),
        )
    })
}

/// An arrangement's routes as a [`ConnectorSource`], inked on demand by a closure (see
/// [`ArrangedPlane::connector_source`]).
pub struct ArrangedConnectors<'a, F> {
    routes: &'a [ArrangedConnector],
    target_extent: Option<(f64, f64)>,
    ink: F,
}

impl<F: Fn(&ArrangedConnector) -> ConnectorInk> ConnectorSource for ArrangedConnectors<'_, F> {
    fn connector_count(&self) -> usize {
        self.routes.len()
    }

    fn bounds(&self, index: usize) -> WorldBounds {
        self.routes[index].bounds
    }

    fn target(&self, index: usize) -> ItemBounds {
        self.routes[index].target
    }

    fn target_extent(&self) -> Option<(f64, f64)> {
        self.target_extent
    }

    fn route(&self, index: usize) -> ConnectorRoute<'_> {
        let route = &self.routes[index];
        ConnectorRoute {
            points: &route.points,
            source: route.source,
            target: route.target,
        }
    }

    fn ink(&self, index: usize) -> ConnectorInk {
        (self.ink)(&self.routes[index])
    }
}

/// A region of an arrangement, as a plane zone's spans.
#[derive(Debug, Clone, PartialEq)]
pub struct ArrangedZone<Z> {
    /// The zone's path, outermost first.
    pub path: Vec<Z>,
    /// Nesting depth: 0 for an outermost zone.
    pub depth: usize,
    /// Index of its outermost zone among the outermost zones (for its hue).
    pub outer: usize,
    /// One rectangle per layer it has items in, in flow order.
    pub spans: Vec<WorldBounds>,
    /// Items in it.
    pub count: usize,
}

/// An arrangement converted for a plane. See the [module docs](self).
#[derive(Debug, Clone)]
pub struct ArrangedPlane<Id, Z> {
    /// The placements, in the arrangement's order.
    pub placed: Vec<ArrangedItem<Id>>,
    /// The placements' rectangles by item id, in the arrangement's order.
    pub index: PlaneIndex,
    /// The routed links, in the arrangement's order. The largest target among them is worked
    /// out when the plane is made, as each connector's bounds are when it is made
    /// ([`ArrangedConnector::bounds`]): replacing one with a connector entering a larger item
    /// leaves it stale, so make the plane again instead (adding or removing routes only stops
    /// [`Self::connector_source`] offering it).
    pub routes: Vec<ArrangedConnector>,
    /// The regions, in the arrangement's order (by depth, then path).
    pub regions: Vec<ArrangedZone<Z>>,
    /// Everything placed.
    pub bounds: WorldBounds,
    /// The arrangement's direction, as the connectors' flow.
    pub flow: ConnectorFlow,
    /// Zones bridging the arrangement's layer gap (see [`Self::options`]).
    pub zone_config: ZoneConfig,
    by_item: BTreeMap<ItemId, usize>,
    /// How many routes there were, and the largest width and height among their targets, when
    /// the plane was made.
    target_extent: (usize, (f64, f64)),
}

impl<Id: Ord + Clone, Z: Clone> ArrangedPlane<Id, Z> {
    /// Arrange `input` and convert the result, mapping ids with `item_id`; the zones bridge the
    /// input's layer gap.
    #[must_use]
    pub fn arrange<K: Ord>(input: &Input<Id, Z, K>, item_id: impl FnMut(&Id) -> ItemId) -> Self
    where
        Z: Ord,
    {
        let mut plane = Self::from_arrangement(&bmux_arrange::arrange(input), item_id);
        plane.zone_config.bridge_gap = input.options.layer_gap;
        plane
    }

    /// Convert `arrangement`, mapping ids with `item_id`. The zones bridge
    /// [`ZoneConfig::DEFAULT`]'s gap (`bmux_arrange`'s default layer gap); set
    /// [`Self::zone_config`] when the arrangement used another.
    #[must_use]
    pub fn from_arrangement(
        arrangement: &Arrangement<Id, Z>,
        mut item_id: impl FnMut(&Id) -> ItemId,
    ) -> Self {
        let placed: Vec<ArrangedItem<Id>> = arrangement
            .items
            .iter()
            .enumerate()
            .map(|(position, placement)| ArrangedItem {
                id: placement.id.clone(),
                item: item_id(&placement.id),
                rect: WorldRect::new(
                    placement.x,
                    placement.y,
                    placement.size.width,
                    placement.size.height,
                ),
                layer: placement.layer,
                folded: arrangement.folds.contains_key(&position),
                degree: arrangement.incoming.get(position).map_or(0, Vec::len)
                    + arrangement.outgoing.get(position).map_or(0, Vec::len),
            })
            .collect();
        let index = PlaneIndex::from_items(placed.iter().map(|p| (p.item, p.rect)));
        let bounds_of = |position: usize| {
            placed.get(position).map_or_else(ItemBounds::default, |p| {
                ItemBounds::new(p.rect.x, p.rect.y, p.rect.width, p.rect.height)
            })
        };
        let routes = arrangement
            .connectors
            .iter()
            .filter_map(|c| {
                Some(ArrangedConnector::new(
                    placed.get(c.from)?.item,
                    placed.get(c.to)?.item,
                    c.points.clone(),
                    bounds_of(c.from),
                    bounds_of(c.to),
                ))
            })
            .collect::<Vec<ArrangedConnector>>();
        let target_extent = (routes.len(), target_extent(&routes));
        let regions = arrangement
            .regions
            .iter()
            .map(|r| ArrangedZone {
                path: r.zone.clone(),
                depth: r.depth,
                outer: r.outermost,
                spans: r
                    .spans
                    .iter()
                    .map(|s| WorldBounds::new(s.min_x, s.min_y, s.max_x, s.max_y))
                    .collect(),
                count: r.count,
            })
            .collect();
        let b = arrangement.bounds;
        let by_item = placed
            .iter()
            .enumerate()
            .map(|(position, p)| (p.item, position))
            .collect();
        Self {
            placed,
            index,
            routes,
            regions,
            bounds: WorldBounds::new(b.min_x, b.min_y, b.max_x, b.max_y),
            flow: match arrangement.direction {
                Direction::LeftToRight => ConnectorFlow::LeftToRight,
                Direction::TopToBottom => ConnectorFlow::TopToBottom,
            },
            zone_config: ZoneConfig::DEFAULT,
            by_item,
            target_extent,
        }
    }

    /// The placement drawn as `item`.
    #[must_use]
    pub fn placement(&self, item: ItemId) -> Option<&ArrangedItem<Id>> {
        self.by_item.get(&item).and_then(|&p| self.placed.get(p))
    }

    /// Plane items for every placement, labelled by `label`, with their degree and (for folded
    /// zones) [`ItemEmphasis::folded`](super::ItemEmphasis::folded) set.
    #[must_use]
    pub fn items<'a>(
        &self,
        mut label: impl FnMut(&ArrangedItem<Id>) -> Cow<'a, str>,
    ) -> BTreeMap<ItemId, PlaneItem<'a>> {
        self.placed
            .iter()
            .map(|p| {
                let mut item = PlaneItem::new(p.item, p.rect, label(p));
                item.degree = p.degree;
                item.emphasis.folded = p.folded;
                (p.item, item)
            })
            .collect()
    }

    /// Connectors along every route, inked by `ink`.
    #[must_use]
    pub fn connectors(
        &self,
        mut ink: impl FnMut(&ArrangedConnector) -> ConnectorInk,
    ) -> Vec<Connector<'_>> {
        self.routes
            .iter()
            .map(|r| Connector::new(&r.points, r.source, r.target, ink(r)))
            .collect()
    }

    /// Every route as a [`ConnectorSource`] inked by `ink`, which a plane calls only for the
    /// connectors near its viewport ([`Plane::connector_source`](super::Plane::connector_source)).
    #[must_use]
    pub fn connector_source<F: Fn(&ArrangedConnector) -> ConnectorInk>(
        &self,
        ink: F,
    ) -> ArrangedConnectors<'_, F> {
        let (count, extent) = self.target_extent;
        ArrangedConnectors {
            routes: &self.routes,
            target_extent: (count == self.routes.len()).then_some(extent),
            ink,
        }
    }

    /// Zones for every region, labelled by `label`.
    #[must_use]
    pub fn zones<'a>(
        &'a self,
        mut label: impl FnMut(&ArrangedZone<Z>) -> Cow<'a, str>,
    ) -> Vec<Zone<'a>> {
        self.regions
            .iter()
            .map(|r| Zone::new(r.depth, r.outer, label(r), r.spans.clone(), r.count))
            .collect()
    }

    /// `options` flowing as the arrangement does, with zones bridging its layer gap.
    #[must_use]
    pub const fn options_from(&self, options: PlaneOptions) -> PlaneOptions {
        PlaneOptions {
            flow: self.flow,
            zones: ZoneConfig {
                bridge_gap: self.zone_config.bridge_gap,
                ..options.zones
            },
            ..options
        }
    }

    /// The default plane options, flowing as the arrangement does, with zones bridging its
    /// layer gap.
    #[must_use]
    pub const fn options(&self) -> PlaneOptions {
        self.options_from(PlaneOptions::DEFAULT)
    }
}

#[cfg(test)]
mod tests {
    use bmux_arrange::{Direction, Input, Item, Options};
    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::Rect;
    use bmux_tui::paint::PaintCx;

    use super::ArrangedPlane;
    use crate::plane::{
        ConnectorFlow, ConnectorInk, ConnectorRoute, ConnectorSource, ItemId, Plane, PlaneState,
        PlaneStyles, WorldBounds,
    };
    use crate::theme::ComponentTheme;

    fn input(direction: Direction, layer_gap: f64) -> Input<u64, &'static str> {
        let mut input = Input {
            direction,
            options: Options {
                layer_gap,
                ..Options::default()
            },
            ..Input::default()
        };
        for (id, zones) in [
            (1, vec!["north", "raw"]),
            (2, vec!["north", "raw"]),
            (3, vec!["north", "clean"]),
            (4, vec!["south"]),
            (5, vec!["south"]),
        ] {
            input.items.push(Item::new(id, 30.0, 4.0).in_zones(zones));
        }
        input.links.extend([(1, 3), (2, 3), (3, 4), (4, 5), (1, 5)]);
        input
    }

    #[test]
    fn arrangements_become_items_connectors_and_zones() {
        let input = input(Direction::LeftToRight, 20.0);
        let arrangement = bmux_arrange::arrange(&input);
        let plane = ArrangedPlane::arrange(&input, |id| ItemId(id * 10));
        assert_eq!(plane.placed.len(), arrangement.items.len());
        for (arranged, placement) in plane.placed.iter().zip(&arrangement.items) {
            assert_eq!(arranged.item, ItemId(placement.id * 10));
            assert_eq!(
                (arranged.rect.x, arranged.rect.y, arranged.rect.width),
                (placement.x, placement.y, placement.size.width)
            );
            assert_eq!(plane.index.rect(arranged.item), Some(arranged.rect));
            assert_eq!(plane.placement(arranged.item), Some(arranged));
        }
        assert_eq!(plane.placement(ItemId(10)).map(|p| p.degree), Some(2));
        assert_eq!(plane.placement(ItemId(30)).map(|p| p.degree), Some(3));
        assert_eq!(plane.routes.len(), arrangement.connectors.len());
        for (route, connector) in plane.routes.iter().zip(&arrangement.connectors) {
            assert_eq!(route.points, connector.points);
            let whole = ConnectorRoute {
                points: &route.points,
                source: route.source,
                target: route.target,
            };
            assert_eq!(route.bounds(), whole.bounds());
            let source = &arrangement.items[connector.from];
            assert_eq!(route.from, ItemId(source.id * 10));
            assert_eq!((route.source.x, route.source.y), (source.x, source.y));
        }
        let names: Vec<String> = plane.regions.iter().map(|r| r.path.join("/")).collect();
        assert_eq!(
            names,
            ["north", "south", "north/clean", "north/raw"],
            "by depth, then path"
        );
        let b = arrangement.bounds;
        assert_eq!(
            plane.bounds,
            WorldBounds::new(b.min_x, b.min_y, b.max_x, b.max_y)
        );
        // Options flow through.
        assert_eq!(plane.flow, ConnectorFlow::LeftToRight);
        assert!((plane.options().zones.bridge_gap - 20.0).abs() < f64::EPSILON);
        let down = ArrangedPlane::arrange(&input_top_to_bottom(), |id| ItemId(*id));
        assert_eq!(down.options().flow, ConnectorFlow::TopToBottom);
        // Borrowed views.
        let items = plane.items(|p| format!("asset {}", p.id).into());
        assert_eq!(items[&ItemId(30)].label, "asset 3");
        assert_eq!(items[&ItemId(30)].degree, 3);
        let ink = ConnectorInk::new(2, bmux_color::Rgb::new(1, 2, 3));
        let connectors = plane.connectors(|_| ink);
        assert_eq!(connectors.len(), plane.routes.len());
        assert_eq!(connectors[0].points, plane.routes[0].points.as_slice());
        let source = plane.connector_source(|_| ink);
        for (index, route) in plane.routes.iter().enumerate() {
            assert_eq!(source.bounds(index), route.bounds());
            assert_eq!(source.target(index), route.target);
            assert_eq!(source.route(index).target, route.target);
        }
        let zones = plane.zones(|z| z.path.last().copied().unwrap_or_default().into());
        assert_eq!(zones[2].label, "clean");
        assert_eq!(zones[2].depth, 1);
    }

    fn input_top_to_bottom() -> Input<u64, &'static str> {
        input(Direction::TopToBottom, 14.0)
    }

    #[test]
    fn folded_zones_are_folded_items() {
        let mut input = input(Direction::LeftToRight, 14.0);
        input.folded.insert(vec!["north", "raw"]);
        let plane = ArrangedPlane::arrange(&input, |id| ItemId(*id));
        let folded: Vec<ItemId> = plane
            .placed
            .iter()
            .filter(|p| p.folded)
            .map(|p| p.item)
            .collect();
        assert_eq!(folded, [ItemId(1)]);
        let items = plane.items(|_| "x".into());
        assert!(items[&ItemId(1)].emphasis.folded);
    }

    #[test]
    fn an_arranged_plane_paints() {
        let input = input(Direction::LeftToRight, 14.0);
        let plane = ArrangedPlane::arrange(&input, |id| ItemId(*id));
        let items = plane.items(|p| format!("item_{}", p.id).into());
        let connectors = plane.connectors(|_| ConnectorInk::new(1, bmux_color::Rgb::new(9, 9, 9)));
        let zones = plane.zones(|z| z.path.join("/").into());
        let area = Rect::new(0, 0, 80, 24);
        let mut state = PlaneState::default();
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        Plane::new(
            &items,
            &plane.index,
            PlaneStyles::from(ComponentTheme::opaque_dark()),
        )
        .connectors(&connectors)
        .zones(&zones)
        .options(plane.options())
        .frame_initially(None)
        .paint(&mut PaintCx::new(&mut frame), &mut state, area);
        drop(frame);
        let text: String = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .filter_map(|(x, y)| buffer.get(bmux_tui::geometry::Point::new(x, y)))
            .map(|c| c.symbol.as_str().to_owned())
            .collect();
        assert!(text.contains("item_3"), "{text}");
    }
}
