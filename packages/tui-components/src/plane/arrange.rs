//! Planes from `bmux_arrange` arrangements (feature `plane-arrange`).
//!
//! [`ArrangedPlane::arrange`] runs [`bmux_arrange::arrange`] over an [`Input`] and converts the
//! result in one call: every placement becomes an item rectangle in a [`PlaneIndex`] (world units
//! are the arrangement's), every routed link a connector between the rectangles of its ends,
//! and every region a [`Zone`]. The arrangement's flow (any of [`bmux_arrange::Flow`]'s four)
//! becomes the connectors' [`ConnectorFlow`] and its layer gap the zones' bridge gap
//! ([`ArrangedPlane::options`]), so a plane drawn with those options follows the arrangement.
//! A zone laid out in a flow of its own ([`Arrangement::zone_flows`]) keeps it: its region and
//! the connectors inside it carry that flow ([`ArrangedZone::flow`], [`ArrangedConnector::flow`]).
//! [`ArrangedPlane::from_arrangement`] converts an arrangement made elsewhere.
//!
//! The caller keeps its own identities: a function maps each arrangement id to the plane's
//! [`ItemId`] (a folded zone is placed at its first member's id, and [`ArrangedItem::folded`]
//! says so). Labels, tones, emphasis and inks stay the caller's: [`ArrangedPlane::items`] builds
//! the [`PlaneItem`]s with a label function (degree and the folded flag filled in), and
//! [`ArrangedPlane::connectors`] and [`ArrangedPlane::zones`] borrow the converted routes and
//! spans with an ink and a label function.
//!
//! # A changing arrangement
//!
//! Item ids come from the caller's mapping, so the same caller id keeps the same [`ItemId`]
//! from one arrangement to the next ([`ArrangedPlane::item_of`] finds it, through a fold for a
//! folded item). [`ArrangedPlane::arrange_with`] arranges close to a previous arrangement with
//! [`Hints`] (layers, order and components stay; pinned items stand where pinned), and with
//! [`ItemTransitions`](super::ItemTransitions) items ease to their new places.
//! [`ArrangedPlane::anchor`] and [`ArrangedPlane::restore_anchor`] keep one item (the
//! selection) at the same screen point across the change, and [`ArrangedPlane::lineage`] gives
//! the selection's upstream and downstream items as [`ItemRole`](super::ItemRole)s. Folded
//! zones are placements standing for their members ([`ArrangedPlane::fold`]);
//! [`ArrangedPlane::clusters`] describes each as a [`ClusterSummary`] for
//! [`ClusterItems`](super::ClusterItems).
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

use bmux_arrange::{Arrangement, Flow, Hints, Input};

use super::camera::PlaneState;
use super::clusters::ClusterSummary;
use super::relayout::{Lineage, PlaneAnchor};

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
    /// The flow it is drawn in when it differs from the plane's: inside a zone laid out in a
    /// flow of its own ([`bmux_arrange::Input::zone_flows`]).
    pub flow: Option<ConnectorFlow>,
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
            flow: None,
            bounds,
        }
    }

    /// Return this connector drawn in `flow` (`None`: the plane's).
    #[must_use]
    pub const fn flowing(mut self, flow: Option<ConnectorFlow>) -> Self {
        self.flow = flow;
        self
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

impl From<Flow> for ConnectorFlow {
    fn from(flow: Flow) -> Self {
        match flow {
            Flow::LeftToRight => Self::LeftToRight,
            Flow::RightToLeft => Self::RightToLeft,
            Flow::TopToBottom => Self::TopToBottom,
            Flow::BottomToTop => Self::BottomToTop,
        }
    }
}

/// The flow of the innermost zone in `arrangement.zone_flows` holding `zone` (or `zone`
/// itself), when it differs from the plane's `flow`.
fn zone_flow<Id, Z: Ord>(
    arrangement: &Arrangement<Id, Z>,
    flow: ConnectorFlow,
    zone: &[Z],
) -> Option<ConnectorFlow> {
    (1..=zone.len())
        .rev()
        .find_map(|k| arrangement.zone_flows.get(&zone[..k]))
        .map(|f| ConnectorFlow::from(*f))
        .filter(|f| *f != flow)
}

/// The zones of `arrangement.zone_flows` with placed items: depth, the bounds of their region
/// (they are laid out as one block, so nothing else lies inside) and flow.
fn flowed_zones<Id, Z: Ord>(
    arrangement: &Arrangement<Id, Z>,
) -> Vec<(usize, WorldBounds, ConnectorFlow)> {
    arrangement
        .regions
        .iter()
        .filter_map(|r| {
            let flow = arrangement.zone_flows.get(&r.zone)?;
            let mut bounds = WorldBounds::EMPTY;
            for s in &r.spans {
                bounds.include_point(s.min_x, s.min_y);
                bounds.include_point(s.max_x, s.max_y);
            }
            Some((r.depth, bounds, ConnectorFlow::from(*flow)))
        })
        .collect()
}

/// The flow a connector between items at `from` and `to` is drawn in, when it differs from
/// the plane's `flow`: that of the innermost flowed zone holding both (no link crosses such a
/// zone's boundary).
fn connector_flow(
    flowed: &[(usize, WorldBounds, ConnectorFlow)],
    flow: ConnectorFlow,
    from: &WorldRect,
    to: &WorldRect,
) -> Option<ConnectorFlow> {
    let inside = |bounds: &WorldBounds, r: &WorldRect| {
        let (x, y) = r.center();
        bounds.contains(&WorldBounds::new(x, y, x, y))
    };
    flowed
        .iter()
        .filter(|(_, bounds, _)| inside(bounds, from) && inside(bounds, to))
        .max_by_key(|(depth, _, _)| *depth)
        .map(|(_, _, f)| *f)
        .filter(|f| *f != flow)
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

    fn flow(&self, index: usize) -> Option<ConnectorFlow> {
        self.routes[index].flow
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
    /// The flow its spans follow when it differs from the plane's: a zone laid out in a flow
    /// of its own, or inside one.
    pub flow: Option<ConnectorFlow>,
}

/// A folded zone of an arrangement, standing as one placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrangedFold<Id, Z> {
    /// The zone's path, outermost first.
    pub zone: Vec<Z>,
    /// The items inside, by arrangement id (ascending).
    pub members: Vec<Id>,
}

/// An arrangement converted for a plane. See the [module docs](self).
#[derive(Debug, Clone)]
pub struct ArrangedPlane<Id, Z> {
    /// The placements, in the arrangement's order.
    pub placed: Vec<ArrangedItem<Id>>,
    /// The placements' rectangles by item id, in the arrangement's order.
    pub index: PlaneIndex,
    /// The regions, in the arrangement's order (by depth, then path).
    pub regions: Vec<ArrangedZone<Z>>,
    /// Everything placed.
    pub bounds: WorldBounds,
    /// The arrangement's direction, as the connectors' flow.
    pub flow: ConnectorFlow,
    /// Zones bridging the arrangement's layer gap (see [`Self::options`]).
    pub zone_config: ZoneConfig,
    by_item: BTreeMap<ItemId, usize>,
    /// The routed links ([`Self::routes`]), read-only so the extent below stays theirs.
    routes: Vec<ArrangedConnector>,
    /// The largest width and height among the routes' targets.
    target_extent: (f64, f64),
    /// Folded zones by the plane id of their placement.
    folds: BTreeMap<ItemId, ArrangedFold<Id, Z>>,
    /// The plane id each arrangement id is drawn as (a fold's for its members).
    ids: BTreeMap<Id, ItemId>,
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

    /// Arrange `input` following `hints` ([`bmux_arrange::arrange_with`]: close to a previous
    /// arrangement, with pinned items where pinned) and convert the result, mapping ids with
    /// `item_id`; the zones bridge the input's layer gap. Returns the arrangement too, to
    /// remember for the next change ([`Hints::set_previous`]).
    #[must_use]
    pub fn arrange_with<K: Ord>(
        input: &Input<Id, Z, K>,
        hints: &Hints<Id>,
        item_id: impl FnMut(&Id) -> ItemId,
    ) -> (Self, Arrangement<Id, Z>)
    where
        Z: Ord,
    {
        let arrangement = bmux_arrange::arrange_with(input, hints);
        let mut plane = Self::from_arrangement(&arrangement, item_id);
        plane.zone_config.bridge_gap = input.options.layer_gap;
        (plane, arrangement)
    }

    /// Convert `arrangement`, mapping ids with `item_id`. The zones bridge
    /// [`ZoneConfig::DEFAULT`]'s gap (`bmux_arrange`'s default layer gap); set
    /// [`Self::zone_config`] when the arrangement used another. Zones laid out in a flow of
    /// their own ([`Arrangement::zone_flows`]) keep it: their regions, and the connectors
    /// inside them, carry that flow.
    #[must_use]
    pub fn from_arrangement(
        arrangement: &Arrangement<Id, Z>,
        mut item_id: impl FnMut(&Id) -> ItemId,
    ) -> Self
    where
        Z: Ord,
    {
        let flow = ConnectorFlow::from(arrangement.flow());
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
        let flowed = flowed_zones(arrangement);
        let routes = arrangement
            .connectors
            .iter()
            .filter_map(|c| {
                let (from, to) = (placed.get(c.from)?, placed.get(c.to)?);
                Some(
                    ArrangedConnector::new(
                        from.item,
                        to.item,
                        c.points.clone(),
                        bounds_of(c.from),
                        bounds_of(c.to),
                    )
                    .flowing(connector_flow(&flowed, flow, &from.rect, &to.rect)),
                )
            })
            .collect::<Vec<ArrangedConnector>>();
        let target_extent = target_extent(&routes);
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
                flow: zone_flow(arrangement, flow, &r.zone),
            })
            .collect();
        let mut ids: BTreeMap<Id, ItemId> = placed.iter().map(|p| (p.id.clone(), p.item)).collect();
        let folds = arrangement
            .folds
            .iter()
            .filter_map(|(position, fold)| {
                let item = placed.get(*position)?.item;
                for member in &fold.members {
                    ids.insert(member.clone(), item);
                }
                Some((
                    item,
                    ArrangedFold {
                        zone: fold.zone.clone(),
                        members: fold.members.clone(),
                    },
                ))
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
            flow,
            zone_config: ZoneConfig::DEFAULT,
            by_item,
            target_extent,
            folds,
            ids,
        }
    }

    /// The plane id arrangement id `id` is drawn as: its own placement's, or for an item in a
    /// folded zone, the fold's.
    #[must_use]
    pub fn item_of(&self, id: &Id) -> Option<ItemId> {
        self.ids.get(id).copied()
    }

    /// The folded zone drawn as `item`, when it stands for one.
    #[must_use]
    pub fn fold(&self, item: ItemId) -> Option<&ArrangedFold<Id, Z>> {
        self.folds.get(&item)
    }

    /// A cluster summary for every folded zone, by plane id, from `summary` (which sees the
    /// placement and the fold's members, and decides the name, status and ink).
    #[must_use]
    pub fn clusters<'a>(
        &self,
        mut summary: impl FnMut(&ArrangedItem<Id>, &ArrangedFold<Id, Z>) -> ClusterSummary<'a>,
    ) -> BTreeMap<ItemId, ClusterSummary<'a>> {
        self.folds
            .iter()
            .filter_map(|(item, fold)| Some((*item, summary(self.placement(*item)?, fold))))
            .collect()
    }

    /// The lineage of `of` along the routed links: what is upstream and downstream of it, as
    /// [`ItemRole`](super::ItemRole)s through [`Lineage::role`].
    #[must_use]
    pub fn lineage(&self, of: Option<ItemId>) -> Lineage {
        Lineage::from_links(of, self.routes.iter().map(|r| (r.from, r.to)))
    }

    /// Where `item`'s center is drawn now ([`PlaneState::anchor`] over this plane's index), to
    /// keep it there after the next arrangement.
    #[must_use]
    pub fn anchor(&self, state: &PlaneState, item: ItemId) -> Option<PlaneAnchor> {
        state.anchor(&self.index, item)
    }

    /// Move the camera so `anchor`'s item, as placed here, is drawn where it was
    /// ([`PlaneState::restore_anchor`]); returns whether this plane places it.
    pub fn restore_anchor(&self, state: &mut PlaneState, anchor: PlaneAnchor) -> bool {
        state.restore_anchor(&self.index, anchor)
    }

    /// The routed links, in the arrangement's order. They are read-only: the largest target
    /// among them is worked out once, when the plane is made, for
    /// [`ConnectorSource::target_extent`]; arrange again to change them.
    #[must_use]
    pub fn routes(&self) -> &[ArrangedConnector] {
        &self.routes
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
            .map(|r| Connector::new(&r.points, r.source, r.target, ink(r)).flowing(r.flow))
            .collect()
    }

    /// Every route as a [`ConnectorSource`] inked by `ink`, which a plane calls only for the
    /// connectors near its viewport ([`Plane::connector_source`](super::Plane::connector_source)).
    #[must_use]
    pub fn connector_source<F: Fn(&ArrangedConnector) -> ConnectorInk>(
        &self,
        ink: F,
    ) -> ArrangedConnectors<'_, F> {
        ArrangedConnectors {
            routes: &self.routes,
            target_extent: Some(self.target_extent),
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
            .map(|r| {
                Zone::new(r.depth, r.outer, label(r), r.spans.clone(), r.count).flowing(r.flow)
            })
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
    use bmux_arrange::{Direction, Flow, Input, Item, Options};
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

    #[test]
    fn a_growing_arrangement_keeps_item_ids_anchors_and_lineage() {
        let mut input = input(Direction::LeftToRight, 14.0);
        let (first, arrangement) =
            ArrangedPlane::arrange_with(&input, &bmux_arrange::Hints::new(), |id| ItemId(id + 100));
        let mut state = PlaneState::default();
        state.set_viewport(Rect::new(0, 0, 80, 24));
        let anchor = first.anchor(&state, ItemId(103)).expect("placed");
        input
            .items
            .push(bmux_arrange::Item::new(6, 30.0, 4.0).in_zones(vec!["south"]));
        input.links.push((3, 6));
        let hints = bmux_arrange::Hints::from_previous(&arrangement);
        let (second, _) = ArrangedPlane::arrange_with(&input, &hints, |id| ItemId(id + 100));
        for id in 1..=5 {
            assert_eq!(second.item_of(&id), Some(ItemId(id + 100)));
            assert_eq!(
                second.placement(ItemId(id + 100)).map(|p| p.layer),
                first.placement(ItemId(id + 100)).map(|p| p.layer)
            );
        }
        assert!(second.restore_anchor(&mut state, anchor));
        let rect = second.index.rect(ItemId(103)).unwrap();
        let (x, y) = rect.center();
        let screen = state.to_screen(x, y);
        assert!((screen.0 - anchor.screen.0).abs() < 1e-9);
        assert!((screen.1 - anchor.screen.1).abs() < 1e-9);
        let lineage = second.lineage(Some(ItemId(103)));
        assert_eq!(lineage.upstream, [ItemId(101), ItemId(102)].into());
        assert_eq!(
            lineage.downstream,
            [ItemId(104), ItemId(105), ItemId(106)].into()
        );
        assert_eq!(lineage.role(ItemId(101)), crate::plane::ItemRole::Upstream);
    }

    #[test]
    fn folds_map_members_and_become_cluster_summaries() {
        let mut input = input(Direction::LeftToRight, 14.0);
        input.folded.insert(vec!["north", "raw"]);
        let plane = ArrangedPlane::arrange(&input, |id| ItemId(*id));
        assert_eq!(
            plane.item_of(&2),
            Some(ItemId(1)),
            "a member maps to its fold"
        );
        let fold = plane.fold(ItemId(1)).expect("folded");
        assert_eq!(fold.members, [1, 2]);
        assert_eq!(fold.zone, ["north", "raw"]);
        assert!(plane.fold(ItemId(3)).is_none());
        let clusters = plane.clusters(|_, fold| {
            crate::plane::ClusterSummary::new(fold.zone.join("/"), fold.members.len())
        });
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[&ItemId(1)].label(), "north/raw ×2");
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

    /// The symbols of `plane` painted over `area`, framed to fit.
    fn painted(plane: &ArrangedPlane<u64, &'static str>, area: Rect) -> String {
        let items = plane.items(|p| format!("item_{}", p.id).into());
        let connectors = plane.connectors(|_| ConnectorInk::new(1, bmux_color::Rgb::new(9, 9, 9)));
        let zones = plane.zones(|z| z.path.join("/").into());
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
        (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .filter_map(|(x, y)| buffer.get(bmux_tui::geometry::Point::new(x, y)))
            .map(|c| c.symbol.as_str().to_owned())
            .collect()
    }

    /// A chain `1 → 2 → 3` of small items flowing `flow`.
    fn chain(flow: Flow) -> Input<u64, &'static str> {
        let mut input = Input::default();
        input.set_flow(flow);
        for id in 1..=3 {
            input.items.push(Item::new(id, 12.0, 4.0));
        }
        input.links.extend([(1, 2), (2, 3)]);
        input
    }

    #[test]
    fn every_flow_draws_arrowheads_pointing_downstream() {
        let arrows = ['⠗', '⡤', '⠺', '⠓'];
        for (flow, expected, arrow) in [
            (Flow::LeftToRight, ConnectorFlow::LeftToRight, '⠗'),
            (Flow::TopToBottom, ConnectorFlow::TopToBottom, '⡤'),
            (Flow::RightToLeft, ConnectorFlow::RightToLeft, '⠺'),
            (Flow::BottomToTop, ConnectorFlow::BottomToTop, '⠓'),
        ] {
            let plane = ArrangedPlane::arrange(&chain(flow), |id| ItemId(*id));
            assert_eq!(plane.flow, expected);
            assert_eq!(plane.options().flow, expected);
            assert!(plane.routes().iter().all(|r| r.flow.is_none()));
            // Downstream lies along the flow: item 3 past item 1.
            let (first, last) = (
                plane.index.rect(ItemId(1)).unwrap(),
                plane.index.rect(ItemId(3)).unwrap(),
            );
            let advance = match expected {
                ConnectorFlow::LeftToRight => last.x - first.x,
                ConnectorFlow::RightToLeft => first.x - last.x,
                ConnectorFlow::TopToBottom => last.y - first.y,
                ConnectorFlow::BottomToTop => first.y - last.y,
            };
            assert!(advance > 0.0, "{flow:?}: {first:?} → {last:?}");
            let text = painted(&plane, Rect::new(0, 0, 100, 40));
            assert_eq!(text.matches(arrow).count(), 2, "{flow:?}: {text}");
            for other in arrows.iter().filter(|a| **a != arrow) {
                assert!(!text.contains(*other), "{flow:?}: a stray {other}");
            }
        }
    }

    #[test]
    fn a_zone_with_its_own_flow_draws_its_connectors_in_it() {
        // The plane flows left to right; zone "box" (1 → 2 → 3) flows top to bottom.
        let mut input: Input<u64, &'static str> = Input::default();
        for id in 1..=3 {
            input
                .items
                .push(Item::new(id, 12.0, 4.0).in_zones(vec!["box"]));
        }
        input
            .items
            .push(Item::new(4, 12.0, 4.0).in_zones(vec!["out"]));
        input
            .items
            .push(Item::new(5, 12.0, 4.0).in_zones(vec!["out"]));
        input.links.extend([(1, 2), (2, 3), (4, 5)]);
        input.zone_flows.insert(vec!["box"], Flow::TopToBottom);
        let plane = ArrangedPlane::arrange(&input, |id| ItemId(*id));
        assert_eq!(plane.flow, ConnectorFlow::LeftToRight);
        for route in plane.routes() {
            let inside = route.from.0 <= 3;
            assert_eq!(
                route.flow,
                inside.then_some(ConnectorFlow::TopToBottom),
                "{:?} → {:?}",
                route.from,
                route.to
            );
            if inside {
                // The route runs down, from the bottom of one item to the top of the next.
                let (start, end) = (route.points[0], route.points[route.points.len() - 1]);
                assert!(end.1 > start.1, "{start:?} → {end:?}");
            }
        }
        let flows: Vec<(String, Option<ConnectorFlow>)> = plane
            .regions
            .iter()
            .map(|r| (r.path.join("/"), r.flow))
            .collect();
        assert_eq!(
            flows,
            [
                ("box".to_owned(), Some(ConnectorFlow::TopToBottom)),
                ("out".to_owned(), None)
            ]
        );
        let zones = plane.zones(|z| z.path.join("/").into());
        assert_eq!(zones[0].flow, Some(ConnectorFlow::TopToBottom));
        let source =
            plane.connector_source(|_| ConnectorInk::new(1, bmux_color::Rgb::new(9, 9, 9)));
        let connectors = plane.connectors(|_| ConnectorInk::new(1, bmux_color::Rgb::new(9, 9, 9)));
        for (index, route) in plane.routes().iter().enumerate() {
            assert_eq!(source.flow(index), route.flow);
            assert_eq!(connectors[index].flow, route.flow);
        }
        // Two downward arrowheads inside the zone, one rightward outside it.
        let text = painted(&plane, Rect::new(0, 0, 100, 40));
        assert_eq!(text.matches('⡤').count(), 2, "{text}");
        assert_eq!(text.matches('⠗').count(), 1, "{text}");
    }
}
