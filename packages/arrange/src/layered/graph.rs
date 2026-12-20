//! The view of a layered graph that the shared ordering and coordinate stages work on.

/// Which side of a zone (cluster) a border vertex bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BorderSide {
    /// The side at the start of the cross axis.
    Left,
    /// The side at the end of the cross axis.
    Right,
}

/// A proper layered graph: every edge joins adjacent layers (long edges are already split
/// into chains of dummy vertices). Vertices are `0..vertex_count()`.
///
/// Both layered pipelines (the cluster pipeline in [`crate::layered`] and the zone pipeline
/// behind [`crate::arrange`]) implement this, so crossing counting, transposition and
/// Brandes–Köpf coordinate assignment exist once.
pub trait LayeredGraph {
    /// Number of vertices.
    fn vertex_count(&self) -> usize;
    /// Upstream neighbours (one layer before).
    fn preds(&self, v: usize) -> &[usize];
    /// Downstream neighbours (one layer after).
    fn succs(&self, v: usize) -> &[usize];
    /// The layer of `v`.
    fn layer(&self, v: usize) -> usize;
    /// Whether `v` is not a real item (a dummy point, a label or a border).
    fn is_dummy(&self, v: usize) -> bool;
    /// The zone and side `v` bounds, for a border vertex.
    fn border(&self, _v: usize) -> Option<(usize, BorderSide)> {
        None
    }
    /// Extent of `v` across the flow.
    fn width(&self, v: usize) -> f64;
    /// Required distance between the centres of `u` and `v` when `u` is just before `v` in
    /// a layer.
    fn separation(&self, u: usize, v: usize) -> f64;
    /// Rounds of border alignment and separation repair after balancing.
    fn settle_rounds(&self) -> usize {
        8
    }
}
