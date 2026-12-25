//! Deterministic layout of plugin-owned regions within a host viewport.
//!
//! Layout requests describe geometry only. Product meaning, rendering, and
//! interaction remain with the owning plugin. The resolver is pure so hosts can
//! validate and cache a layout revision without invoking plugins on a render
//! pass.

use crate::ExtensionRect;
use std::collections::{BTreeMap, BTreeSet};
use switchy_thread::sync::RwLock;
use switchy_thread::sync::atomic::{AtomicU64, Ordering};

/// Stable identity of one plugin-owned layout request.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct PluginLayoutId {
    pub owner_plugin_id: String,
    pub local_id: String,
}

impl PluginLayoutId {
    #[must_use]
    pub fn new(owner_plugin_id: impl Into<String>, local_id: impl Into<String>) -> Self {
        Self {
            owner_plugin_id: owner_plugin_id.into(),
            local_id: local_id.into(),
        }
    }
}

/// Process-local allocation consumer, paired with a local presentation companion.
/// Hosts notify after resolution and before reading the resulting surface snapshot.
pub type AllocationHandler = switchy_thread::sync::Arc<dyn Fn(ExtensionRect) + Send + Sync>;

/// Allocation callbacks owned by one presentation. Independent instances may
/// reuse layout identities without replacing or notifying each other's handlers.
#[derive(Default)]
pub struct AllocationRegistry {
    handlers: RwLock<BTreeMap<PluginLayoutId, AllocationHandler>>,
}

impl AllocationRegistry {
    /// Register or replace a callback within this presentation.
    pub fn register(&self, id: PluginLayoutId, handler: AllocationHandler) {
        if let Ok(mut handlers) = self.handlers.write() {
            handlers.insert(id, handler);
        }
    }

    /// Release a callback within this presentation.
    pub fn remove(&self, id: &PluginLayoutId) {
        if let Ok(mut handlers) = self.handlers.write() {
            handlers.remove(id);
        }
    }

    /// Deliver geometry outside the registry lock, permitting reentrant removal.
    /// Consumers must suppress unchanged successful publications.
    pub fn notify(&self, id: &PluginLayoutId, rect: ExtensionRect) {
        let handler = self
            .handlers
            .read()
            .ok()
            .and_then(|handlers| handlers.get(id).cloned());
        if let Some(handler) = handler {
            handler(rect);
        }
    }
}

/// Viewport edge from which a region is split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LayoutEdge {
    Top,
    Right,
    Bottom,
    Left,
}

/// Extent of a split along its edge's axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LayoutExtent {
    Cells(u16),
    Percent(u8),
    Bounded {
        preferred: u16,
        minimum: u16,
        maximum: u16,
    },
    Responsive {
        preferred: u16,
        collapsed: u16,
        collapse_below: u16,
    },
    /// `preferred` cells, but never so many that fewer than `reserve` cells
    /// of the region remain for what follows, unless that leaves fewer than
    /// `minimum` cells.
    Reserving {
        preferred: u16,
        minimum: u16,
        reserve: u16,
    },
    Fill,
}

impl LayoutExtent {
    fn resolve(self, available: u16) -> u16 {
        match self {
            Self::Cells(cells) => cells.min(available),
            Self::Percent(percent) => {
                let percent = percent.min(100);
                let scaled = u32::from(available) * u32::from(percent) / 100;
                u16::try_from(scaled).unwrap_or(available)
            }
            Self::Bounded {
                preferred,
                minimum,
                maximum,
            } => {
                let lower = minimum.min(maximum);
                preferred.clamp(lower, maximum).min(available)
            }
            Self::Responsive {
                preferred,
                collapsed,
                collapse_below,
            } => {
                if available < collapse_below {
                    collapsed.min(available)
                } else {
                    preferred.min(available)
                }
            }
            Self::Reserving {
                preferred,
                minimum,
                reserve,
            } => preferred
                .min(available.saturating_sub(reserve))
                .max(minimum.min(preferred))
                .min(available),
            Self::Fill => available,
        }
    }
}

/// How a request participates in allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LayoutOperation {
    /// Allocate an edge region and remove it from the remaining region.
    Split {
        edge: LayoutEdge,
        extent: LayoutExtent,
    },
    /// Allocate the current remaining region without consuming it.
    Overlay,
    /// Retain stable identity while allocating no visible region.
    Hidden,
}

/// One independently owned layout request.
///
/// Requests participate in one flat root-viewport sequence. They do not name a
/// parent or target another request: a split consumes the current remainder,
/// while an overlay or hidden request observes that same remainder without
/// consuming it. Producers subdivide an allocation internally when they need a
/// nested arrangement.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginLayoutRequest {
    pub id: PluginLayoutId,
    pub order: i32,
    pub operation: LayoutOperation,
}

impl PluginLayoutRequest {
    #[must_use]
    pub const fn split(
        id: PluginLayoutId,
        order: i32,
        edge: LayoutEdge,
        extent: LayoutExtent,
    ) -> Self {
        Self {
            id,
            order,
            operation: LayoutOperation::Split { edge, extent },
        }
    }

    #[must_use]
    pub const fn overlay(id: PluginLayoutId, order: i32) -> Self {
        Self {
            id,
            order,
            operation: LayoutOperation::Overlay,
        }
    }

    #[must_use]
    pub const fn hidden(id: PluginLayoutId, order: i32) -> Self {
        Self {
            id,
            order,
            operation: LayoutOperation::Hidden,
        }
    }
}

/// Resolved region for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLayoutAllocation {
    pub id: PluginLayoutId,
    pub rect: ExtensionRect,
}

/// Complete deterministic resolution of a request set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLayoutResolution {
    pub allocations: Vec<PluginLayoutAllocation>,
    pub remaining: ExtensionRect,
}

/// Retained layout intent published by one plugin owner.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginLayoutSnapshot {
    pub revision: u64,
    pub requests: Vec<PluginLayoutRequest>,
}

/// Outcome of replacing one owner's retained layout intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginLayoutPublishOutcome {
    Applied,
    Unchanged,
    Stale,
}

/// Validation failure for retained layout publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginLayoutPublishError {
    EmptyOwner,
    TooManyRequests { count: usize, maximum: usize },
    OwnerMismatch { id: PluginLayoutId },
    DuplicateId { id: PluginLayoutId },
    ConflictingRevision,
}

impl std::fmt::Display for PluginLayoutPublishError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyOwner => formatter.write_str("plugin layout owner must not be empty"),
            Self::TooManyRequests { count, maximum } => write!(
                formatter,
                "plugin layout snapshot has {count} requests; maximum is {maximum}"
            ),
            Self::OwnerMismatch { id } => write!(
                formatter,
                "layout request '{}:{}' does not belong to the publishing owner",
                id.owner_plugin_id, id.local_id
            ),
            Self::DuplicateId { id } => write!(
                formatter,
                "layout request identity '{}:{}' is duplicated",
                id.owner_plugin_id, id.local_id
            ),
            Self::ConflictingRevision => {
                formatter.write_str("layout revision conflicts with retained owner state")
            }
        }
    }
}

impl std::error::Error for PluginLayoutPublishError {}

/// Thread-safe retained snapshots keyed by plugin owner.
///
/// Publication validates and clones only on update. Render/layout consumers can
/// snapshot the flattened requests after an event wakes them; no plugin call is
/// required on the frame path.
#[derive(Debug)]
pub struct PluginLayoutRegistry {
    maximum_requests_per_owner: usize,
    snapshots: RwLock<BTreeMap<String, PluginLayoutSnapshot>>,
    revision_tx: switchy_async::sync::watch::Sender<u64>,
    /// The revision `revision_tx` holds, mirrored so reading it takes no lock.
    revision: AtomicU64,
}

/// Owner-bound retained layout publisher.
///
/// Dropping the handle removes all state published through it, providing a
/// lifecycle-safe default for in-process plugin adapters.
#[derive(Debug)]
pub struct PluginLayoutPublisher<'a> {
    registry: &'a PluginLayoutRegistry,
    owner_plugin_id: String,
}

impl PluginLayoutPublisher<'_> {
    /// Replace this owner's complete retained layout snapshot.
    ///
    /// # Errors
    ///
    /// Returns the same validation and revision errors as
    /// [`PluginLayoutRegistry::publish`].
    pub fn publish(
        &self,
        snapshot: PluginLayoutSnapshot,
    ) -> Result<PluginLayoutPublishOutcome, PluginLayoutPublishError> {
        self.registry.publish(&self.owner_plugin_id, snapshot)
    }
}

impl Drop for PluginLayoutPublisher<'_> {
    fn drop(&mut self) {
        self.registry.remove_owner(&self.owner_plugin_id);
    }
}

impl PluginLayoutRegistry {
    #[must_use]
    pub fn new(maximum_requests_per_owner: usize) -> Self {
        let (revision_tx, _) = switchy_async::sync::watch::channel(0);
        Self {
            maximum_requests_per_owner,
            snapshots: RwLock::new(BTreeMap::new()),
            revision_tx,
            revision: AtomicU64::new(0),
        }
    }

    /// Create an owner-bound publisher that cleans up retained state on drop.
    #[must_use]
    pub fn publisher(&self, owner_plugin_id: impl Into<String>) -> PluginLayoutPublisher<'_> {
        PluginLayoutPublisher {
            registry: self,
            owner_plugin_id: owner_plugin_id.into(),
        }
    }

    /// Replace all retained requests owned by `owner_plugin_id`.
    ///
    /// # Errors
    ///
    /// Returns validation or conflicting-revision errors. A poisoned registry
    /// lock is reported as [`PluginLayoutPublishError::ConflictingRevision`]
    /// rather than panicking on a plugin publication path.
    pub fn publish(
        &self,
        owner_plugin_id: &str,
        snapshot: PluginLayoutSnapshot,
    ) -> Result<PluginLayoutPublishOutcome, PluginLayoutPublishError> {
        validate_snapshot(owner_plugin_id, &snapshot, self.maximum_requests_per_owner)?;
        let mut snapshots = self
            .snapshots
            .write()
            .map_err(|_| PluginLayoutPublishError::ConflictingRevision)?;
        if let Some(current) = snapshots.get(owner_plugin_id) {
            if snapshot.revision < current.revision {
                return Ok(PluginLayoutPublishOutcome::Stale);
            }
            if snapshot.revision == current.revision {
                return if snapshot == *current {
                    Ok(PluginLayoutPublishOutcome::Unchanged)
                } else {
                    Err(PluginLayoutPublishError::ConflictingRevision)
                };
            }
        }
        snapshots.insert(owner_plugin_id.to_string(), snapshot);
        drop(snapshots);
        self.notify_changed();
        Ok(PluginLayoutPublishOutcome::Applied)
    }

    /// Add `request` to its owner's retained requests, or replace the one
    /// with its id, leaving the owner's others: for an owner whose parts
    /// (several mounted UIs, say) each publish their own request.
    ///
    /// # Errors
    ///
    /// The owner's requests with it would not be a valid snapshot.
    pub fn upsert_request(
        &self,
        request: PluginLayoutRequest,
    ) -> Result<PluginLayoutPublishOutcome, PluginLayoutPublishError> {
        let owner = request.id.owner_plugin_id.clone();
        self.edit_owner(&owner, |requests| {
            match requests.iter_mut().find(|current| current.id == request.id) {
                Some(current) if *current == request => return false,
                Some(current) => *current = request,
                None => requests.push(request),
            }
            true
        })
    }

    /// Take down one retained request, leaving its owner's others.
    pub fn remove_request(&self, id: &PluginLayoutId) -> bool {
        self.edit_owner(&id.owner_plugin_id, |requests| {
            let before = requests.len();
            requests.retain(|request| request.id != *id);
            requests.len() != before
        })
        .is_ok_and(|outcome| outcome == PluginLayoutPublishOutcome::Applied)
    }

    /// Change `owner`'s requests in place (under one lock, so concurrent
    /// edits of one owner do not lose each other): `edit` says whether it
    /// changed anything.
    fn edit_owner(
        &self,
        owner: &str,
        edit: impl FnOnce(&mut Vec<PluginLayoutRequest>) -> bool,
    ) -> Result<PluginLayoutPublishOutcome, PluginLayoutPublishError> {
        let mut snapshots = self
            .snapshots
            .write()
            .map_err(|_| PluginLayoutPublishError::ConflictingRevision)?;
        let current = snapshots.get(owner);
        let mut requests = current
            .map(|snapshot| snapshot.requests.clone())
            .unwrap_or_default();
        if !edit(&mut requests) {
            return Ok(PluginLayoutPublishOutcome::Unchanged);
        }
        if requests.is_empty() {
            snapshots.remove(owner);
        } else {
            let snapshot = PluginLayoutSnapshot {
                revision: current.map_or(1, |snapshot| snapshot.revision.saturating_add(1)),
                requests,
            };
            validate_snapshot(owner, &snapshot, self.maximum_requests_per_owner)?;
            snapshots.insert(owner.to_owned(), snapshot);
        }
        drop(snapshots);
        self.notify_changed();
        Ok(PluginLayoutPublishOutcome::Applied)
    }

    /// Remove all retained intent for an owner, as on plugin disable or unload.
    pub fn remove_owner(&self, owner_plugin_id: &str) -> bool {
        let removed = self
            .snapshots
            .write()
            .ok()
            .and_then(|mut snapshots| snapshots.remove(owner_plugin_id))
            .is_some();
        if removed {
            self.notify_changed();
        }
        removed
    }

    /// Subscribe to successful retained-state replacements and owner removal.
    #[must_use]
    pub fn subscribe(&self) -> switchy_async::sync::watch::Receiver<u64> {
        self.revision_tx.subscribe()
    }

    /// The revision [`Self::subscribe`] reports, read without subscribing or locking: a receiver
    /// made only to read it wakes the sender's waiters when it drops.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn notify_changed(&self) {
        self.revision_tx.send_modify(|revision| {
            *revision = revision.wrapping_add(1);
            self.revision.store(*revision, Ordering::Release);
        });
    }

    pub fn clear(&self) -> usize {
        let removed = self.snapshots.write().map_or(0, |mut snapshots| {
            let count = snapshots.len();
            snapshots.clear();
            count
        });
        if removed > 0 {
            self.notify_changed();
        }
        removed
    }

    /// Current retained revision for one owner.
    #[must_use]
    pub fn owner_revision(&self, owner_plugin_id: &str) -> Option<u64> {
        self.snapshots.read().ok().and_then(|snapshots| {
            snapshots
                .get(owner_plugin_id)
                .map(|snapshot| snapshot.revision)
        })
    }

    /// Snapshot all retained requests for deterministic host-side resolution.
    #[must_use]
    pub fn requests(&self) -> Vec<PluginLayoutRequest> {
        self.snapshots
            .read()
            .map(|snapshots| {
                snapshots
                    .values()
                    .flat_map(|snapshot| snapshot.requests.iter().cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[must_use]
    pub fn owner_count(&self) -> usize {
        self.snapshots.read().map_or(0, |snapshots| snapshots.len())
    }
}

fn validate_snapshot(
    owner_plugin_id: &str,
    snapshot: &PluginLayoutSnapshot,
    maximum_requests_per_owner: usize,
) -> Result<(), PluginLayoutPublishError> {
    if owner_plugin_id.is_empty() {
        return Err(PluginLayoutPublishError::EmptyOwner);
    }
    if snapshot.requests.len() > maximum_requests_per_owner {
        return Err(PluginLayoutPublishError::TooManyRequests {
            count: snapshot.requests.len(),
            maximum: maximum_requests_per_owner,
        });
    }
    let mut ids = BTreeSet::new();
    for request in &snapshot.requests {
        if request.id.owner_plugin_id != owner_plugin_id {
            return Err(PluginLayoutPublishError::OwnerMismatch {
                id: request.id.clone(),
            });
        }
        if !ids.insert(request.id.clone()) {
            return Err(PluginLayoutPublishError::DuplicateId {
                id: request.id.clone(),
            });
        }
    }
    Ok(())
}

/// Resolve flat root-viewport requests in `(order, owner_plugin_id, local_id)`
/// order.
///
/// Requests have no parent relationship and cannot target another request's
/// allocation. Each operation is evaluated against the current root remainder;
/// only a split consumes it. This keeps composition deterministic across
/// independently owned producers without exposing product relationships.
///
/// `minimum_remaining` reserves a lower bound for the final host-owned region.
/// Each split is clamped independently, so malformed or oversized requests
/// cannot consume that region. Duplicate identities are rejected because they
/// would make update/removal ownership ambiguous.
///
/// # Errors
///
/// Returns the duplicated identity when two requests use the same ID.
pub fn resolve_plugin_layout(
    viewport: ExtensionRect,
    minimum_remaining: (u16, u16),
    requests: &[PluginLayoutRequest],
) -> Result<PluginLayoutResolution, PluginLayoutId> {
    let mut identities = BTreeSet::new();
    for request in requests {
        if !identities.insert(request.id.clone()) {
            return Err(request.id.clone());
        }
    }

    let mut ordered = requests.to_vec();
    ordered.sort_by(|left, right| {
        (left.order, &left.id.owner_plugin_id, &left.id.local_id).cmp(&(
            right.order,
            &right.id.owner_plugin_id,
            &right.id.local_id,
        ))
    });

    let minimum_width = minimum_remaining.0.min(viewport.w);
    let minimum_height = minimum_remaining.1.min(viewport.h);
    let mut remaining = viewport;
    let mut allocations = Vec::with_capacity(ordered.len());

    for request in ordered {
        let rect = match request.operation {
            LayoutOperation::Overlay => remaining,
            LayoutOperation::Hidden => ExtensionRect::new(remaining.x, remaining.y, 0, 0),
            LayoutOperation::Split { edge, extent } => {
                split_region(&mut remaining, edge, extent, minimum_width, minimum_height)
            }
        };
        allocations.push(PluginLayoutAllocation {
            id: request.id,
            rect,
        });
    }

    Ok(PluginLayoutResolution {
        allocations,
        remaining,
    })
}

fn split_region(
    remaining: &mut ExtensionRect,
    edge: LayoutEdge,
    extent: LayoutExtent,
    minimum_width: u16,
    minimum_height: u16,
) -> ExtensionRect {
    match edge {
        LayoutEdge::Top | LayoutEdge::Bottom => {
            let available = remaining.h.saturating_sub(minimum_height);
            let height = extent.resolve(remaining.h).min(available);
            let y = if matches!(edge, LayoutEdge::Bottom) {
                remaining
                    .y
                    .saturating_add(remaining.h.saturating_sub(height))
            } else {
                remaining.y
            };
            let allocated = ExtensionRect::new(remaining.x, y, remaining.w, height);
            remaining.h = remaining.h.saturating_sub(height);
            if matches!(edge, LayoutEdge::Top) {
                remaining.y = remaining.y.saturating_add(height);
            }
            allocated
        }
        LayoutEdge::Left | LayoutEdge::Right => {
            let available = remaining.w.saturating_sub(minimum_width);
            let width = extent.resolve(remaining.w).min(available);
            let x = if matches!(edge, LayoutEdge::Right) {
                remaining
                    .x
                    .saturating_add(remaining.w.saturating_sub(width))
            } else {
                remaining.x
            };
            let allocated = ExtensionRect::new(x, remaining.y, width, remaining.h);
            remaining.w = remaining.w.saturating_sub(width);
            if matches!(edge, LayoutEdge::Left) {
                remaining.x = remaining.x.saturating_add(width);
            }
            allocated
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parts of one owner publish their own requests: adding, replacing and
    /// removing one leaves the others.
    #[test]
    fn requests_of_one_owner_are_kept_apart() {
        let registry = PluginLayoutRegistry::new(8);
        let changes = registry.subscribe();
        let request = |name: &str, cells| {
            PluginLayoutRequest::split(
                PluginLayoutId::new("owner", name),
                0,
                LayoutEdge::Right,
                LayoutExtent::Cells(cells),
            )
        };
        assert_eq!(
            registry.upsert_request(request("a", 10)),
            Ok(PluginLayoutPublishOutcome::Applied)
        );
        registry.upsert_request(request("b", 5)).unwrap();
        assert_eq!(
            registry.upsert_request(request("b", 5)),
            Ok(PluginLayoutPublishOutcome::Unchanged)
        );
        registry.upsert_request(request("a", 12)).unwrap();
        assert_eq!(registry.requests(), vec![request("a", 12), request("b", 5)]);
        assert!(registry.remove_request(&PluginLayoutId::new("owner", "a")));
        assert_eq!(registry.requests(), vec![request("b", 5)]);
        assert!(registry.remove_request(&PluginLayoutId::new("owner", "b")));
        assert_eq!(registry.owner_revision("owner"), None);
        assert_ne!(registry.revision(), 0);
        assert_eq!(registry.revision(), *changes.borrow());
    }

    #[test]
    fn allocation_registries_isolate_identical_layout_ids() {
        let first = AllocationRegistry::default();
        let second = AllocationRegistry::default();
        let id = PluginLayoutId::new("example", "content");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        first.register(
            id.clone(),
            std::sync::Arc::new(move |_| {
                observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }),
        );
        second.register(
            id.clone(),
            std::sync::Arc::new(|_| panic!("foreign presentation notified")),
        );
        first.notify(&id, ExtensionRect::new(0, 0, 10, 10));
        second.remove(&id);
        first.notify(&id, ExtensionRect::new(0, 0, 20, 20));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn allocation_handler_can_unregister_during_notification() {
        let id = PluginLayoutId::new("allocation-lifecycle-test", "content");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let target = id.clone();
        let registry = std::sync::Arc::new(AllocationRegistry::default());
        let owner = std::sync::Arc::downgrade(&registry);
        registry.register(
            id.clone(),
            std::sync::Arc::new(move |rect| {
                assert_eq!(rect, ExtensionRect::new(1, 2, 3, 4));
                observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Some(registry) = owner.upgrade() {
                    registry.remove(&target);
                }
            }),
        );
        registry.notify(&id, ExtensionRect::new(1, 2, 3, 4));
        registry.notify(&id, ExtensionRect::new(1, 2, 3, 4));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    fn request(
        owner: &str,
        local: &str,
        order: i32,
        operation: LayoutOperation,
    ) -> PluginLayoutRequest {
        PluginLayoutRequest {
            id: PluginLayoutId::new(owner, local),
            order,
            operation,
        }
    }

    #[test]
    fn geometry_matrix_preserves_host_content_and_bounds_allocations() {
        for (width, height) in [(1, 1), (20, 5), (80, 24), (240, 80)] {
            let requests = [
                request(
                    "tab",
                    "top",
                    10,
                    LayoutOperation::Split {
                        edge: LayoutEdge::Top,
                        extent: LayoutExtent::Cells(1),
                    },
                ),
                request(
                    "side",
                    "left",
                    20,
                    LayoutOperation::Split {
                        edge: LayoutEdge::Left,
                        extent: LayoutExtent::Responsive {
                            preferred: 28,
                            collapsed: 8,
                            collapse_below: 80,
                        },
                    },
                ),
            ];
            let resolved =
                resolve_plugin_layout(ExtensionRect::new(0, 0, width, height), (1, 1), &requests)
                    .unwrap();
            assert!(resolved.remaining.w >= 1 && resolved.remaining.h >= 1);
            for allocation in resolved.allocations {
                assert!(allocation.rect.right() <= width);
                assert!(allocation.rect.bottom() <= height);
            }
        }
    }

    #[test]
    fn responsive_extent_collapses_below_threshold() {
        let request = request(
            "owner",
            "responsive",
            0,
            LayoutOperation::Split {
                edge: LayoutEdge::Left,
                extent: LayoutExtent::Responsive {
                    preferred: 28,
                    collapsed: 8,
                    collapse_below: 80,
                },
            },
        );
        let wide = resolve_plugin_layout(
            ExtensionRect::new(0, 0, 100, 24),
            (1, 1),
            std::slice::from_ref(&request),
        )
        .unwrap();
        let narrow =
            resolve_plugin_layout(ExtensionRect::new(0, 0, 60, 24), (1, 1), &[request]).unwrap();
        assert_eq!(wide.allocations[0].rect.w, 28);
        assert_eq!(narrow.allocations[0].rect.w, 8);
    }

    #[test]
    fn reserving_extent_leaves_its_reserve_for_what_follows() {
        let reserving = |width| {
            let request = request(
                "owner",
                "reserving",
                0,
                LayoutOperation::Split {
                    edge: LayoutEdge::Left,
                    extent: LayoutExtent::Reserving {
                        preferred: 40,
                        minimum: 4,
                        reserve: 20,
                    },
                },
            );
            let resolved =
                resolve_plugin_layout(ExtensionRect::new(0, 0, width, 24), (1, 1), &[request])
                    .unwrap();
            (resolved.allocations[0].rect.w, resolved.remaining.w)
        };
        assert_eq!(reserving(100), (40, 60));
        assert_eq!(reserving(50), (30, 20));
        // Never below its minimum, and never past the host's own remainder.
        assert_eq!(reserving(15), (4, 11));
        assert_eq!(reserving(3), (2, 1));
    }

    #[test]
    fn edge_splits_compose_and_preserve_the_minimum_remainder() {
        let resolved = resolve_plugin_layout(
            ExtensionRect::new(0, 0, 120, 40),
            (20, 5),
            &[
                request(
                    "second",
                    "bottom",
                    20,
                    LayoutOperation::Split {
                        edge: LayoutEdge::Bottom,
                        extent: LayoutExtent::Cells(1),
                    },
                ),
                request(
                    "first",
                    "left",
                    10,
                    LayoutOperation::Split {
                        edge: LayoutEdge::Left,
                        extent: LayoutExtent::Cells(28),
                    },
                ),
            ],
        )
        .unwrap();

        assert_eq!(
            resolved.allocations[0].rect,
            ExtensionRect::new(0, 0, 28, 40)
        );
        assert_eq!(
            resolved.allocations[1].rect,
            ExtensionRect::new(28, 39, 92, 1)
        );
        assert_eq!(resolved.remaining, ExtensionRect::new(28, 0, 92, 39));
    }

    #[test]
    fn bounded_and_fill_extents_respect_constraints_and_host_remainder() {
        let resolved = resolve_plugin_layout(
            ExtensionRect::new(0, 0, 50, 20),
            (10, 4),
            &[
                request(
                    "bounded",
                    "left",
                    0,
                    LayoutOperation::Split {
                        edge: LayoutEdge::Left,
                        extent: LayoutExtent::Bounded {
                            preferred: 20,
                            minimum: 8,
                            maximum: 12,
                        },
                    },
                ),
                request(
                    "fill",
                    "top",
                    1,
                    LayoutOperation::Split {
                        edge: LayoutEdge::Top,
                        extent: LayoutExtent::Fill,
                    },
                ),
            ],
        )
        .unwrap();

        assert_eq!(
            resolved.allocations[0].rect,
            ExtensionRect::new(0, 0, 12, 20)
        );
        assert_eq!(
            resolved.allocations[1].rect,
            ExtensionRect::new(12, 0, 38, 16)
        );
        assert_eq!(resolved.remaining, ExtensionRect::new(12, 16, 38, 4));
    }

    #[test]
    fn bounded_extent_normalizes_an_inverted_range() {
        assert_eq!(
            LayoutExtent::Bounded {
                preferred: 7,
                minimum: 12,
                maximum: 5,
            }
            .resolve(20),
            5
        );
    }

    #[test]
    #[ignore = "manual performance baseline; run with --release --ignored --nocapture"]
    fn layout_resolution_benchmark() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITERATIONS: u32 = 20_000;
        for request_count in [2_usize, 8, 64] {
            let requests = (0..request_count)
                .map(|index| {
                    let edge = match index % 4 {
                        0 => LayoutEdge::Top,
                        1 => LayoutEdge::Right,
                        2 => LayoutEdge::Bottom,
                        _ => LayoutEdge::Left,
                    };
                    request(
                        &format!("owner-{index:02}"),
                        "region",
                        i32::try_from(request_count - index).unwrap(),
                        LayoutOperation::Split {
                            edge,
                            extent: LayoutExtent::Bounded {
                                preferred: u16::try_from(index % 7 + 1).unwrap(),
                                minimum: 0,
                                maximum: 8,
                            },
                        },
                    )
                })
                .collect::<Vec<_>>();
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                black_box(
                    resolve_plugin_layout(
                        ExtensionRect::new(0, 0, 240, 80),
                        (1, 1),
                        black_box(&requests),
                    )
                    .unwrap(),
                );
            }
            let elapsed = started.elapsed();
            let average_ns = elapsed.as_nanos() / u128::from(ITERATIONS);
            println!(
                "layout requests={request_count} iterations={ITERATIONS} average_ns={average_ns}"
            );
        }
    }

    #[test]
    fn no_requests_preserve_the_complete_host_viewport() {
        let viewport = ExtensionRect::new(3, 4, 80, 24);
        let resolved = resolve_plugin_layout(viewport, (1, 1), &[]).unwrap();

        assert_eq!(
            resolved.allocations,
            [] as [crate::layout::PluginLayoutAllocation; 0]
        );
        assert_eq!(resolved.remaining, viewport);
    }

    #[test]
    fn hidden_request_preserves_identity_without_consuming_space() {
        let viewport = ExtensionRect::new(3, 4, 20, 10);
        let resolved = resolve_plugin_layout(
            viewport,
            (1, 1),
            &[request("owner", "hidden", 0, LayoutOperation::Hidden)],
        )
        .unwrap();

        assert_eq!(resolved.remaining, viewport);
        assert_eq!(resolved.allocations[0].id.local_id, "hidden");
        assert_eq!(resolved.allocations[0].rect, ExtensionRect::new(3, 4, 0, 0));
    }

    #[test]
    fn stable_identity_breaks_equal_order_ties() {
        let resolved = resolve_plugin_layout(
            ExtensionRect::new(0, 0, 10, 10),
            (1, 1),
            &[
                request("z", "one", 0, LayoutOperation::Overlay),
                request("a", "one", 0, LayoutOperation::Overlay),
            ],
        )
        .unwrap();

        assert_eq!(resolved.allocations[0].id.owner_plugin_id, "a");
        assert_eq!(resolved.allocations[1].id.owner_plugin_id, "z");
    }

    #[test]
    fn oversized_splits_cannot_consume_the_minimum_remainder() {
        let resolved = resolve_plugin_layout(
            ExtensionRect::new(5, 7, 30, 12),
            (8, 4),
            &[
                request(
                    "one",
                    "left",
                    0,
                    LayoutOperation::Split {
                        edge: LayoutEdge::Left,
                        extent: LayoutExtent::Percent(100),
                    },
                ),
                request(
                    "two",
                    "top",
                    1,
                    LayoutOperation::Split {
                        edge: LayoutEdge::Top,
                        extent: LayoutExtent::Cells(u16::MAX),
                    },
                ),
            ],
        )
        .unwrap();

        assert_eq!(resolved.remaining, ExtensionRect::new(27, 15, 8, 4));
    }

    #[test]
    fn duplicate_identity_is_rejected() {
        let duplicate = PluginLayoutId::new("owner", "same");
        let result = resolve_plugin_layout(
            ExtensionRect::new(0, 0, 10, 10),
            (1, 1),
            &[
                PluginLayoutRequest {
                    id: duplicate.clone(),
                    order: 0,
                    operation: LayoutOperation::Overlay,
                },
                request("between", "other", 1, LayoutOperation::Overlay),
                PluginLayoutRequest {
                    id: duplicate.clone(),
                    order: 2,
                    operation: LayoutOperation::Overlay,
                },
            ],
        );

        assert_eq!(result, Err(duplicate));
    }

    #[test]
    fn top_right_and_overlay_allocations_use_the_current_remainder() {
        let resolved = resolve_plugin_layout(
            ExtensionRect::new(10, 20, 40, 30),
            (1, 1),
            &[
                request(
                    "one",
                    "top",
                    0,
                    LayoutOperation::Split {
                        edge: LayoutEdge::Top,
                        extent: LayoutExtent::Cells(3),
                    },
                ),
                request(
                    "two",
                    "right",
                    1,
                    LayoutOperation::Split {
                        edge: LayoutEdge::Right,
                        extent: LayoutExtent::Cells(5),
                    },
                ),
                request("three", "overlay", 2, LayoutOperation::Overlay),
            ],
        )
        .unwrap();

        assert_eq!(
            resolved.allocations[0].rect,
            ExtensionRect::new(10, 20, 40, 3)
        );
        assert_eq!(
            resolved.allocations[1].rect,
            ExtensionRect::new(45, 23, 5, 27)
        );
        assert_eq!(
            resolved.allocations[2].rect,
            ExtensionRect::new(10, 23, 35, 27)
        );
        assert_eq!(resolved.remaining, ExtensionRect::new(10, 23, 35, 27));
    }

    #[test]
    fn bounded_exhaustive_splits_stay_inside_viewport_and_preserve_minimum() {
        let edges = [
            LayoutEdge::Top,
            LayoutEdge::Right,
            LayoutEdge::Bottom,
            LayoutEdge::Left,
        ];
        for width in 0..=12 {
            for height in 0..=8 {
                let viewport = ExtensionRect::new(7, 9, width, height);
                let minimum = (width.min(3), height.min(2));
                for first_edge in edges {
                    for second_edge in edges {
                        let resolved = resolve_plugin_layout(
                            viewport,
                            minimum,
                            &[
                                request(
                                    "one",
                                    "first",
                                    0,
                                    LayoutOperation::Split {
                                        edge: first_edge,
                                        extent: LayoutExtent::Percent(67),
                                    },
                                ),
                                request(
                                    "two",
                                    "second",
                                    1,
                                    LayoutOperation::Split {
                                        edge: second_edge,
                                        extent: LayoutExtent::Cells(5),
                                    },
                                ),
                            ],
                        )
                        .unwrap();

                        assert!(contains(viewport, resolved.remaining));
                        assert!(resolved.remaining.w >= minimum.0);
                        assert!(resolved.remaining.h >= minimum.1);
                        for allocation in &resolved.allocations {
                            assert!(contains(viewport, allocation.rect));
                            assert!(!intersects(allocation.rect, resolved.remaining));
                        }
                        assert!(!intersects(
                            resolved.allocations[0].rect,
                            resolved.allocations[1].rect
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn registry_exposes_current_owner_revision() {
        let registry = PluginLayoutRegistry::new(2);
        assert_eq!(registry.owner_revision("owner"), None);
        assert_eq!(
            registry.publish(
                "owner",
                PluginLayoutSnapshot {
                    revision: 9,
                    requests: vec![request("owner", "main", 0, LayoutOperation::Overlay)],
                },
            ),
            Ok(PluginLayoutPublishOutcome::Applied)
        );
        assert_eq!(registry.owner_revision("owner"), Some(9));
        assert!(registry.remove_owner("owner"));
        assert_eq!(registry.owner_revision("owner"), None);
    }

    #[test]
    fn layout_publication_errors_are_actionable() {
        let id = PluginLayoutId::new("owner", "region");
        assert_eq!(
            PluginLayoutPublishError::DuplicateId { id: id.clone() }.to_string(),
            "layout request identity 'owner:region' is duplicated"
        );
        assert_eq!(
            PluginLayoutPublishError::OwnerMismatch { id }.to_string(),
            "layout request 'owner:region' does not belong to the publishing owner"
        );
    }

    #[test]
    fn registry_replaces_owner_snapshot_and_ignores_stale_updates() {
        let registry = PluginLayoutRegistry::new(4);
        let first = PluginLayoutSnapshot {
            revision: 2,
            requests: vec![request("owner", "first", 0, LayoutOperation::Overlay)],
        };
        assert_eq!(
            registry.publish("owner", first.clone()),
            Ok(PluginLayoutPublishOutcome::Applied)
        );
        assert_eq!(
            registry.publish("owner", first),
            Ok(PluginLayoutPublishOutcome::Unchanged)
        );
        assert_eq!(
            registry.publish(
                "owner",
                PluginLayoutSnapshot {
                    revision: 1,
                    requests: Vec::new(),
                },
            ),
            Ok(PluginLayoutPublishOutcome::Stale)
        );
        assert_eq!(registry.requests().len(), 1);

        assert_eq!(
            registry.publish(
                "owner",
                PluginLayoutSnapshot {
                    revision: 3,
                    requests: vec![request("owner", "replacement", 0, LayoutOperation::Overlay,)],
                },
            ),
            Ok(PluginLayoutPublishOutcome::Applied)
        );
        assert_eq!(registry.requests()[0].id.local_id, "replacement");
        let resolved_before_remove = resolve_plugin_layout(
            ExtensionRect::new(0, 0, 80, 24),
            (1, 1),
            &registry.requests(),
        )
        .unwrap();
        assert_eq!(resolved_before_remove.allocations.len(), 1);
        assert!(registry.remove_owner("owner"));
        assert_eq!(
            registry.requests(),
            [] as [crate::layout::PluginLayoutRequest; 0]
        );
        let resolved_after_remove = resolve_plugin_layout(
            ExtensionRect::new(0, 0, 80, 24),
            (1, 1),
            &registry.requests(),
        )
        .unwrap();
        assert_eq!(
            resolved_after_remove.allocations,
            [] as [crate::layout::PluginLayoutAllocation; 0]
        );
        assert_eq!(
            resolved_after_remove.remaining,
            ExtensionRect::new(0, 0, 80, 24)
        );
    }

    #[test]
    fn registry_rejects_invalid_owner_duplicate_limit_and_conflict() {
        let registry = PluginLayoutRegistry::new(1);
        let valid = PluginLayoutSnapshot {
            revision: 1,
            requests: vec![request("owner", "one", 0, LayoutOperation::Overlay)],
        };
        assert_eq!(
            registry.publish("", valid.clone()),
            Err(PluginLayoutPublishError::EmptyOwner)
        );
        assert!(matches!(
            registry.publish("other", valid.clone()),
            Err(PluginLayoutPublishError::OwnerMismatch { .. })
        ));
        assert!(matches!(
            registry.publish(
                "owner",
                PluginLayoutSnapshot {
                    revision: 1,
                    requests: vec![
                        request("owner", "same", 0, LayoutOperation::Overlay),
                        request("owner", "same", 1, LayoutOperation::Overlay),
                    ],
                },
            ),
            Err(PluginLayoutPublishError::TooManyRequests { .. })
        ));
        assert_eq!(
            registry.publish("owner", valid),
            Ok(PluginLayoutPublishOutcome::Applied)
        );
        assert_eq!(
            registry.publish(
                "owner",
                PluginLayoutSnapshot {
                    revision: 1,
                    requests: Vec::new(),
                },
            ),
            Err(PluginLayoutPublishError::ConflictingRevision)
        );
    }

    #[test]
    fn owner_bound_publisher_removes_retained_state_on_drop() {
        let registry = PluginLayoutRegistry::new(4);
        let mut revisions = registry.subscribe();
        {
            let publisher = registry.publisher("owner");
            assert_eq!(
                publisher.publish(PluginLayoutSnapshot {
                    revision: 1,
                    requests: vec![request("owner", "main", 0, LayoutOperation::Overlay)],
                }),
                Ok(PluginLayoutPublishOutcome::Applied)
            );
            assert_eq!(registry.owner_count(), 1);
            revisions.borrow_and_update();
        }

        assert_eq!(registry.owner_count(), 0);
        assert_eq!(
            registry.requests(),
            [] as [crate::layout::PluginLayoutRequest; 0]
        );
        assert!(revisions.has_changed().unwrap());
    }

    #[test]
    fn registry_notifies_only_when_retained_state_changes() {
        let registry = PluginLayoutRegistry::new(4);
        let mut revisions = registry.subscribe();
        let snapshot = PluginLayoutSnapshot {
            revision: 1,
            requests: vec![request("owner", "main", 0, LayoutOperation::Overlay)],
        };

        assert_eq!(
            registry.publish("owner", snapshot.clone()),
            Ok(PluginLayoutPublishOutcome::Applied)
        );
        assert!(revisions.has_changed().unwrap());
        revisions.borrow_and_update();

        assert_eq!(
            registry.publish("owner", snapshot),
            Ok(PluginLayoutPublishOutcome::Unchanged)
        );
        assert!(!revisions.has_changed().unwrap());

        assert!(registry.remove_owner("owner"));
        assert!(revisions.has_changed().unwrap());
        revisions.borrow_and_update();
        assert!(!registry.remove_owner("owner"));
        assert!(!revisions.has_changed().unwrap());
    }

    #[test]
    fn registry_rejects_duplicate_ids_within_the_owner_limit() {
        let registry = PluginLayoutRegistry::new(2);
        assert!(matches!(
            registry.publish(
                "owner",
                PluginLayoutSnapshot {
                    revision: 1,
                    requests: vec![
                        request("owner", "same", 0, LayoutOperation::Overlay),
                        request("owner", "same", 1, LayoutOperation::Overlay),
                    ],
                },
            ),
            Err(PluginLayoutPublishError::DuplicateId { .. })
        ));
    }

    fn contains(outer: ExtensionRect, inner: ExtensionRect) -> bool {
        inner.x >= outer.x
            && inner.y >= outer.y
            && inner.right() <= outer.right()
            && inner.bottom() <= outer.bottom()
    }

    fn intersects(left: ExtensionRect, right: ExtensionRect) -> bool {
        !left.is_empty()
            && !right.is_empty()
            && left.x < right.right()
            && left.right() > right.x
            && left.y < right.bottom()
            && left.bottom() > right.y
    }
}
