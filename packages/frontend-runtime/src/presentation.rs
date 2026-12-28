//! Direct delivery of the retained compositor's owned prepared output.
//!
//! This module does not compose a second scene or encode a transport frame.
//! `stage` admits only the current attach identity and projection viewport;
//! staging a newer revision supersedes older work without changing interaction
//! authority. `present` invokes a synchronous backend acceptance callback only
//! for the latest staged delivery. Success means the *complete* output has been
//! accepted, not queued for later drawing. Failure preserves the last committed
//! delivery. The exclusive authority borrow serializes acceptance with rebinding
//! and supersession; callers must not acknowledge an asynchronous queue as output.
//!
//! An asynchronous backend (a window drawing on its own thread) instead `admit`s
//! the latest staged delivery with a [`PresentationReceipt`] and returns at once;
//! the backend settles the receipt after actual output, and only then does the
//! delivery become committed (`settle`).
//!
//! The viewport is a presentation cell grid, not execution geometry or pixels.
//! Native adapters own logical/physical pixel conversion outside this contract.

use std::sync::Arc;

use bmux_tui::{geometry::Rect, presentation::PreparedPresentation};
use switchy_uuid::Uuid;

/// Provenance of one complete prepared output, scoped to an attach lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationIdentity {
    pub epoch: Uuid,
    pub revision: u64,
    pub attached_id: Uuid,
    pub viewport_generation: u64,
}

/// Where one program's content lies in an output, for a window that draws something over it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameRegion {
    pub id: Uuid,
    pub name: Option<String>,
    pub rect: Rect,
    /// The parts of `rect` that nothing opaque covers.
    pub visible: Vec<Rect>,
    /// Whether it takes the keys.
    pub focused: bool,
    /// What is selected in it, a run of cells for each row.
    pub selection: Vec<Rect>,
    /// Grows with every output of the program.
    pub output: u64,
}

/// Owned output from the canonical retained preparation path, never ANSI/browser data.
#[derive(Debug, Clone)]
pub struct PreparedDelivery {
    pub identity: PresentationIdentity,
    /// Effective pointer intent resolved against this delivery's retained scene.
    /// None means unavailable, not an instruction to inherit a hidden target.
    pub pointer_shape: Option<bmux_attach_pipeline::pointer_shape::ResolvedPointerShape>,
    pub prepared: Arc<PreparedPresentation>,
    /// Where the programs' contents lie, from the bottom up.
    pub regions: Arc<[FrameRegion]>,
}

/// Failed provenance admission; no backend output or interaction commit occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryRejection {
    UnsupportedGridFragments,
    Identity,
    Viewport,
    Stale,
    Superseded,
}

/// Provenance rejection or unsuccessful complete backend output.
#[derive(Debug, PartialEq, Eq)]
pub enum DeliveryError<E> {
    Rejected(DeliveryRejection),
    Output(E),
}

impl std::fmt::Display for DeliveryRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "prepared delivery rejected: {self:?}")
    }
}
impl std::error::Error for DeliveryRejection {}
impl<E: std::fmt::Display> std::fmt::Display for DeliveryError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(error) => error.fmt(f),
            Self::Output(error) => error.fmt(f),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for DeliveryError<E> {}

/// Acceptance gate, not a resource manager, compositor, or independent hit map.
///
/// Consumers route input through `committed()` only. The retained prepared value
/// carries cells, hits, cursor, focus, images, selection, semantics and damage
/// together; none may be promoted independently of backend acceptance.
#[derive(Debug)]
pub struct PresentationAuthority {
    epoch: Uuid,
    attached_id: Uuid,
    viewport_generation: u64,
    area: Rect,
    latest: Option<PreparedDelivery>,
    highest_revision: u64,
    committed: Option<PreparedDelivery>,
    /// Admitted deliveries whose output has not been settled yet, oldest first.
    in_flight: std::collections::VecDeque<PreparedDelivery>,
}

/// The most admitted deliveries an authority remembers while their output is unsettled.
/// A backend keeping only the latest frame (a mailbox) settles or supersedes the older
/// ones; past this bound the oldest is forgotten, as if it had been superseded.
const MAX_IN_FLIGHT: usize = 4;

/// How an admitted delivery's output ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresentationOutcome {
    /// The complete output was shown.
    Presented,
    /// A newer delivery replaced it before it was output.
    Superseded,
    /// Output failed or was refused.
    Failed(String),
}

type Settle = Box<dyn FnOnce(PresentationOutcome) + Send + Sync>;

/// The answer owed for one delivery admitted by an asynchronous backend.
///
/// The producer hands this to the backend with the delivery and goes on; the backend
/// settles it once it has actually output the frame ([`Self::presented`]) or not. Only a
/// `Presented` settlement commits interaction authority. Dropping an unsettled receipt
/// settles it as failed, so a frame lost on the way is never taken as shown.
pub struct PresentationReceipt {
    identity: PresentationIdentity,
    settle: Option<Settle>,
}

impl std::fmt::Debug for PresentationReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresentationReceipt")
            .field("identity", &self.identity)
            .field("settled", &self.settle.is_none())
            .finish()
    }
}

impl PresentationReceipt {
    /// A receipt for `identity` that reports its outcome to `settle`, once.
    pub fn new(
        identity: PresentationIdentity,
        settle: impl FnOnce(PresentationOutcome) + Send + Sync + 'static,
    ) -> Self {
        Self {
            identity,
            settle: Some(Box::new(settle)),
        }
    }

    /// The delivery this receipt answers for.
    #[must_use]
    pub const fn identity(&self) -> PresentationIdentity {
        self.identity
    }

    /// The complete output was shown.
    pub fn presented(self) {
        self.settle(PresentationOutcome::Presented);
    }

    /// A newer delivery replaced this one before output.
    pub fn superseded(self) {
        self.settle(PresentationOutcome::Superseded);
    }

    /// Output failed or was refused.
    pub fn failed(self, reason: impl Into<String>) {
        self.settle(PresentationOutcome::Failed(reason.into()));
    }

    /// Report `outcome`.
    pub fn settle(mut self, outcome: PresentationOutcome) {
        if let Some(settle) = self.settle.take() {
            settle(outcome);
        }
    }
}

impl Drop for PresentationReceipt {
    fn drop(&mut self) {
        if let Some(settle) = self.settle.take() {
            settle(PresentationOutcome::Failed(
                "presentation receipt dropped before output".into(),
            ));
        }
    }
}

impl PresentationAuthority {
    #[must_use]
    pub const fn new(epoch: Uuid, attached_id: Uuid, viewport_generation: u64, area: Rect) -> Self {
        Self {
            epoch,
            attached_id,
            viewport_generation,
            area,
            latest: None,
            highest_revision: 0,
            committed: None,
            in_flight: std::collections::VecDeque::new(),
        }
    }

    /// Invalidate pending work when attach target or presentation viewport changes.
    /// The previous scene is discarded as input authority; displayed pixels are
    /// the backend's responsibility until replacement. Revisions remain monotonic
    /// across retarget/viewport changes within the same epoch.
    pub fn rebind(&mut self, epoch: Uuid, attached_id: Uuid, viewport_generation: u64, area: Rect) {
        if (
            self.epoch,
            self.attached_id,
            self.viewport_generation,
            self.area,
        ) != (epoch, attached_id, viewport_generation, area)
        {
            if self.epoch != epoch {
                self.highest_revision = 0;
            }
            self.epoch = epoch;
            self.attached_id = attached_id;
            self.viewport_generation = viewport_generation;
            self.area = area;
            self.latest = None;
            self.committed = None;
            self.in_flight.clear();
        }
    }

    fn validate(&self, delivery: &PreparedDelivery) -> Result<(), DeliveryRejection> {
        let id = delivery.identity;
        if id.epoch != self.epoch || id.attached_id != self.attached_id {
            return Err(DeliveryRejection::Identity);
        }
        if id.viewport_generation != self.viewport_generation
            || delivery.prepared.buffer().area() != self.area
        {
            return Err(DeliveryRejection::Viewport);
        }
        Ok(())
    }

    /// Advertise the newest complete candidate before scheduling backend work.
    ///
    /// # Errors
    /// Rejects mismatched identity/viewport and non-increasing revisions.
    pub fn stage(&mut self, delivery: &PreparedDelivery) -> Result<(), DeliveryRejection> {
        self.validate(delivery)?;
        if delivery.identity.revision <= self.highest_revision {
            return Err(DeliveryRejection::Stale);
        }
        self.highest_revision = delivery.identity.revision;
        self.latest = Some(delivery.clone());
        Ok(())
    }

    /// Deliver the latest staged value and atomically promote its interaction data.
    /// Retries of a failed output may reuse the staged candidate until superseded.
    ///
    /// # Errors
    /// Rejects stale/superseded provenance before output, or returns backend failure.
    pub fn present<T, E>(
        &mut self,
        delivery: PreparedDelivery,
        output: impl FnOnce(&PreparedDelivery) -> Result<T, E>,
    ) -> Result<T, DeliveryError<E>> {
        delivery
            .prepared
            .require_uniform_grid()
            .map_err(|_| DeliveryError::Rejected(DeliveryRejection::UnsupportedGridFragments))?;
        self.present_with_grid_fragments(delivery, output)
    }

    /// Accept a backend explicitly supporting retained grids and winning clips.
    /// The same complete-output and provenance transaction as `present` applies.
    /// # Errors
    /// Returns rejection or backend failure without advancing interaction state.
    pub fn present_with_grid_fragments<T, E>(
        &mut self,
        delivery: PreparedDelivery,
        output: impl FnOnce(&PreparedDelivery) -> Result<T, E>,
    ) -> Result<T, DeliveryError<E>> {
        self.validate(&delivery).map_err(DeliveryError::Rejected)?;
        if !self.latest.as_ref().is_some_and(|latest| {
            latest.identity == delivery.identity
                && Arc::ptr_eq(&latest.prepared, &delivery.prepared)
        }) {
            return Err(DeliveryError::Rejected(DeliveryRejection::Superseded));
        }
        if self
            .committed
            .as_ref()
            .is_some_and(|committed| committed.identity == delivery.identity)
        {
            return Err(DeliveryError::Rejected(DeliveryRejection::Stale));
        }
        let result = output(&delivery).map_err(DeliveryError::Output)?;
        self.committed = Some(delivery);
        Ok(result)
    }

    /// Hand the latest staged value to an asynchronous backend without committing it:
    /// interaction authority moves only when [`Self::settle`] reports it presented.
    ///
    /// # Errors
    /// Rejects the same stale/superseded provenance as [`Self::present_with_grid_fragments`].
    pub fn admit(&mut self, delivery: &PreparedDelivery) -> Result<(), DeliveryRejection> {
        self.validate(delivery)?;
        if !self.latest.as_ref().is_some_and(|latest| {
            latest.identity == delivery.identity
                && Arc::ptr_eq(&latest.prepared, &delivery.prepared)
        }) {
            return Err(DeliveryRejection::Superseded);
        }
        if self
            .committed
            .as_ref()
            .is_some_and(|committed| committed.identity.revision >= delivery.identity.revision)
            || self
                .in_flight
                .iter()
                .any(|pending| pending.identity == delivery.identity)
        {
            return Err(DeliveryRejection::Stale);
        }
        if self.in_flight.len() == MAX_IN_FLIGHT {
            self.in_flight.pop_front();
        }
        self.in_flight.push_back(delivery.clone());
        Ok(())
    }

    /// Settle an admitted delivery. A presented one becomes the committed scene (when it is
    /// still of the current binding and newer than the committed one), and every older
    /// admitted delivery is forgotten: the backend shows only its latest frame. Any other
    /// outcome forgets that delivery alone. Returns whether authority moved.
    pub fn settle(&mut self, identity: PresentationIdentity, presented: bool) -> bool {
        let Some(index) = self
            .in_flight
            .iter()
            .position(|pending| pending.identity == identity)
        else {
            return false;
        };
        if !presented {
            self.in_flight.remove(index);
            return false;
        }
        let delivery = self.in_flight.drain(..=index).next_back();
        let Some(delivery) = delivery.filter(|delivery| self.validate(delivery).is_ok()) else {
            return false;
        };
        if self
            .committed
            .as_ref()
            .is_some_and(|committed| committed.identity.revision >= identity.revision)
        {
            return false;
        }
        self.committed = Some(delivery);
        true
    }

    /// Whether no admitted delivery newer than the committed scene awaits settlement: the
    /// committed scene is what the producer last handed out.
    #[must_use]
    pub fn settled(&self) -> bool {
        let committed = self
            .committed
            .as_ref()
            .map_or(0, |committed| committed.identity.revision);
        self.in_flight
            .iter()
            .all(|pending| pending.identity.revision <= committed)
    }

    /// Identity of the latest staged delivery for the current binding.
    #[must_use]
    pub fn latest_identity(&self) -> Option<PresentationIdentity> {
        self.latest
            .as_ref()
            .filter(|delivery| self.validate(delivery).is_ok())
            .map(|delivery| delivery.identity)
    }

    /// Last accepted complete scene for the current binding; no pending metadata.
    #[must_use]
    pub fn committed(&self) -> Option<&PreparedDelivery> {
        self.committed
            .as_ref()
            .filter(|delivery| self.validate(delivery).is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::{damage::Damage, presentation::PresentationState};

    fn candidate(epoch: Uuid, target: Uuid, revision: u64, generation: u64) -> PreparedDelivery {
        let prepared = PresentationState::new(Rect::new(0, 0, 2, 1))
            .prepare(Damage::Full, |_| {})
            .unwrap();
        PreparedDelivery {
            identity: PresentationIdentity {
                epoch,
                attached_id: target,
                revision,
                viewport_generation: generation,
            },
            pointer_shape: None,
            prepared: Arc::new(prepared),
            regions: Arc::default(),
        }
    }

    #[test]
    fn fragments_require_opt_in_and_failed_output_preserves_commit() {
        use bmux_tui::{
            buffer::Buffer,
            geometry::Point,
            presentation::{GridTransform, PreparedGridFragment, PresentationLimits},
        };
        let epoch = Uuid::nil();
        let target = Uuid::from_u128(1);
        let mut authority = PresentationAuthority::new(epoch, target, 1, Rect::new(0, 0, 2, 1));
        let first = candidate(epoch, target, 1, 1);
        authority.stage(&first).unwrap();
        authority.present(first, |_| Ok::<_, ()>(())).unwrap();
        let mut next = candidate(epoch, target, 2, 1);
        Arc::make_mut(&mut next.prepared)
            .set_grid_fragments(
                vec![
                    PreparedGridFragment::new(
                        "content",
                        Arc::new(Buffer::empty(Rect::new(0, 0, 1, 1))),
                        GridTransform::new(Point::new(0, 0), 2000).unwrap(),
                        vec![Rect::new(0, 0, 2, 1)],
                    )
                    .unwrap()
                    .with_overlays(vec![
                        bmux_tui::presentation::PreparedGridOverlay::new(
                            Arc::new(Buffer::empty(Rect::new(1, 0, 1, 1))),
                            Rect::new(1, 0, 1, 1),
                            false,
                        )
                        .unwrap(),
                    ])
                    .unwrap(),
                ],
                PresentationLimits {
                    max_cells: 10,
                    max_entries: 10,
                    max_bytes: 1024,
                },
            )
            .unwrap();
        authority.stage(&next).unwrap();
        assert!(matches!(
            authority
                .present::<(), ()>(next.clone(), |_| panic!("unsupported output must not run")),
            Err(DeliveryError::<()>::Rejected(
                DeliveryRejection::UnsupportedGridFragments
            ))
        ));
        assert!(
            authority
                .present_with_grid_fragments(next.clone(), |_| Err::<(), _>("failed"))
                .is_err()
        );
        assert_eq!(authority.committed().unwrap().identity.revision, 1);
        authority
            .present_with_grid_fragments(next, |_| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(
            authority
                .committed()
                .unwrap()
                .prepared
                .grid_fragments()
                .len(),
            1
        );
    }

    #[test]
    fn failure_preserves_commit_and_retry_accepts_complete_owned_value() {
        let epoch = Uuid::nil();
        let target = Uuid::from_u128(1);
        let mut authority = PresentationAuthority::new(epoch, target, 1, Rect::new(0, 0, 2, 1));
        let first = candidate(epoch, target, 1, 1);
        authority.stage(&first).unwrap();
        authority.present(first, |_| Ok::<_, ()>(())).unwrap();
        let next = candidate(epoch, target, 2, 1);
        authority.stage(&next).unwrap();
        assert_eq!(
            authority.present(next.clone(), |_| Err::<(), _>("lost surface")),
            Err(DeliveryError::Output("lost surface"))
        );
        assert_eq!(authority.committed().unwrap().identity.revision, 1);
        let prepared = next.prepared.clone();
        authority.present(next, |_| Ok::<_, ()>(())).unwrap();
        assert!(Arc::ptr_eq(
            &authority.committed().unwrap().prepared,
            &prepared
        ));
    }

    #[test]
    fn supersession_never_calls_backend_or_advances_authority() {
        let epoch = Uuid::nil();
        let target = Uuid::from_u128(1);
        let mut authority = PresentationAuthority::new(epoch, target, 1, Rect::new(0, 0, 2, 1));
        let old = candidate(epoch, target, 1, 1);
        let new = candidate(epoch, target, 2, 1);
        authority.stage(&old).unwrap();
        authority.stage(&new).unwrap();
        assert_eq!(
            authority.present(old, |_| -> Result<(), ()> { panic!("stale output") }),
            Err(DeliveryError::Rejected(DeliveryRejection::Superseded))
        );
        assert!(authority.committed().is_none());
        authority.present(new.clone(), |_| Ok::<_, ()>(())).unwrap();
        assert_eq!(authority.stage(&new), Err(DeliveryRejection::Stale));
        assert_eq!(
            authority.present(new, |_| -> Result<(), ()> { panic!("duplicate output") }),
            Err(DeliveryError::Rejected(DeliveryRejection::Stale))
        );
    }

    #[test]
    fn matching_identity_cannot_substitute_a_different_prepared_scene() {
        let epoch = Uuid::nil();
        let target = Uuid::from_u128(1);
        let mut authority = PresentationAuthority::new(epoch, target, 1, Rect::new(0, 0, 2, 1));
        let original = candidate(epoch, target, 1, 1);
        authority.stage(&original).unwrap();
        let substitute = candidate(epoch, target, 1, 1);
        assert_eq!(
            authority.present(substitute, |_| -> Result<(), ()> {
                panic!("substituted output")
            }),
            Err(DeliveryError::Rejected(DeliveryRejection::Superseded))
        );
        assert!(authority.committed().is_none());
        authority.present(original, |_| Ok::<_, ()>(())).unwrap();
    }

    #[test]
    fn admitted_delivery_commits_only_when_presented() {
        let epoch = Uuid::nil();
        let target = Uuid::from_u128(1);
        let mut authority = PresentationAuthority::new(epoch, target, 1, Rect::new(0, 0, 2, 1));
        let first = candidate(epoch, target, 1, 1);
        authority.stage(&first).unwrap();
        authority.admit(&first).unwrap();
        assert!(authority.committed().is_none());
        assert!(!authority.settled());
        assert_eq!(authority.admit(&first), Err(DeliveryRejection::Stale));
        assert!(authority.settle(first.identity, true));
        assert_eq!(authority.committed().unwrap().identity, first.identity);
        assert!(authority.settled());
        // A second settlement of the same delivery moves nothing.
        assert!(!authority.settle(first.identity, true));
    }

    #[test]
    fn presenting_a_later_admission_forgets_superseded_ones() {
        let epoch = Uuid::nil();
        let target = Uuid::from_u128(1);
        let mut authority = PresentationAuthority::new(epoch, target, 1, Rect::new(0, 0, 2, 1));
        let first = candidate(epoch, target, 1, 1);
        authority.stage(&first).unwrap();
        authority.admit(&first).unwrap();
        let second = candidate(epoch, target, 2, 1);
        authority.stage(&second).unwrap();
        // Only the latest staged value may be handed out.
        assert_eq!(authority.admit(&first), Err(DeliveryRejection::Superseded));
        authority.admit(&second).unwrap();
        let third = candidate(epoch, target, 3, 1);
        authority.stage(&third).unwrap();
        authority.admit(&third).unwrap();
        // The backend showed the first while the later ones were on their way.
        assert!(authority.settle(first.identity, true));
        assert_eq!(authority.committed().unwrap().identity.revision, 1);
        assert!(!authority.settled());
        // The second never reached output; the third did.
        assert!(!authority.settle(second.identity, false));
        assert!(!authority.settled());
        assert!(authority.settle(third.identity, true));
        assert_eq!(authority.committed().unwrap().identity.revision, 3);
        assert!(authority.settled());
    }

    #[test]
    fn failed_settlement_keeps_commit_and_unsettles_nothing() {
        let epoch = Uuid::nil();
        let target = Uuid::from_u128(1);
        let mut authority = PresentationAuthority::new(epoch, target, 1, Rect::new(0, 0, 2, 1));
        let first = candidate(epoch, target, 1, 1);
        authority.stage(&first).unwrap();
        authority.admit(&first).unwrap();
        authority.settle(first.identity, true);
        let second = candidate(epoch, target, 2, 1);
        authority.stage(&second).unwrap();
        authority.admit(&second).unwrap();
        assert!(!authority.settle(second.identity, false));
        assert_eq!(authority.committed().unwrap().identity.revision, 1);
        assert!(authority.settled());
        // A stale settlement for a delivery it never admitted moves nothing.
        assert!(!authority.settle(candidate(epoch, target, 9, 1).identity, true));
    }

    #[test]
    fn rebinding_forgets_unsettled_admissions() {
        let epoch = Uuid::nil();
        let target = Uuid::from_u128(1);
        let area = Rect::new(0, 0, 2, 1);
        let mut authority = PresentationAuthority::new(epoch, target, 1, area);
        let first = candidate(epoch, target, 1, 1);
        authority.stage(&first).unwrap();
        authority.admit(&first).unwrap();
        assert_eq!(authority.latest_identity(), Some(first.identity));
        authority.rebind(epoch, target, 2, area);
        assert_eq!(authority.latest_identity(), None);
        assert!(!authority.settle(first.identity, true));
        assert!(authority.committed().is_none());
        assert!(authority.settled());
    }

    #[test]
    fn in_flight_admissions_stay_bounded() {
        let epoch = Uuid::nil();
        let target = Uuid::from_u128(1);
        let mut authority = PresentationAuthority::new(epoch, target, 1, Rect::new(0, 0, 2, 1));
        let mut admitted = Vec::new();
        for revision in 1..=10 {
            let next = candidate(epoch, target, revision, 1);
            authority.stage(&next).unwrap();
            authority.admit(&next).unwrap();
            admitted.push(next.identity);
        }
        assert_eq!(authority.in_flight.len(), MAX_IN_FLIGHT);
        // The oldest were forgotten; the latest still commits.
        assert!(!authority.settle(admitted[0], true));
        assert!(authority.settle(admitted[9], true));
        assert!(authority.settled());
    }

    #[test]
    fn receipts_report_once_and_dropping_one_reports_failure() {
        let identity = candidate(Uuid::nil(), Uuid::from_u128(1), 1, 1).identity;
        let outcomes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = |outcomes: &Arc<std::sync::Mutex<Vec<PresentationOutcome>>>| {
            let outcomes = Arc::clone(outcomes);
            move |outcome| outcomes.lock().unwrap().push(outcome)
        };
        PresentationReceipt::new(identity, record(&outcomes)).presented();
        PresentationReceipt::new(identity, record(&outcomes)).superseded();
        PresentationReceipt::new(identity, record(&outcomes)).failed("lost");
        drop(PresentationReceipt::new(identity, record(&outcomes)));
        let receipt = PresentationReceipt::new(identity, record(&outcomes));
        assert_eq!(receipt.identity(), identity);
        assert_eq!(
            *outcomes.lock().unwrap(),
            [
                PresentationOutcome::Presented,
                PresentationOutcome::Superseded,
                PresentationOutcome::Failed("lost".into()),
                PresentationOutcome::Failed("presentation receipt dropped before output".into()),
            ]
        );
        drop(receipt);
        assert_eq!(outcomes.lock().unwrap().len(), 5);
    }

    #[test]
    fn viewport_and_retarget_invalidate_old_input_and_pending_work() {
        let epoch = Uuid::nil();
        let target = Uuid::from_u128(1);
        let area = Rect::new(0, 0, 2, 1);
        let mut authority = PresentationAuthority::new(epoch, target, 1, area);
        let first = candidate(epoch, target, 1, 1);
        authority.stage(&first).unwrap();
        authority
            .present(first.clone(), |_| Ok::<_, ()>(()))
            .unwrap();
        authority.rebind(epoch, target, 2, area);
        assert!(authority.committed().is_none());
        assert_eq!(authority.stage(&first), Err(DeliveryRejection::Viewport));
        let resized = candidate(epoch, target, 2, 2);
        authority.stage(&resized).unwrap();
        authority.rebind(epoch, Uuid::from_u128(2), 2, area);
        assert_eq!(authority.stage(&resized), Err(DeliveryRejection::Identity));
        authority.rebind(epoch, target, 2, Rect::new(0, 0, 3, 1));
        assert_eq!(authority.stage(&resized), Err(DeliveryRejection::Viewport));
    }
}
