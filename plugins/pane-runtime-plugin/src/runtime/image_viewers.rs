//! Whether anyone may see a pane's images: what a program that asks for Kitty graphics is told
//! follows it.
//!
//! Its lock is taken by the threads that read the panes' output, with a pane's state locked, and
//! by the runtime manager. Nothing else is locked while it is held.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bmux_session_models::{ClientId, SessionId};
use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};

/// Who is attached where, and which of them show no images.
#[derive(Clone, Debug, Default)]
pub(crate) struct ImageViewers(Arc<Mutex<Viewers>>);

#[derive(Debug, Default)]
struct Viewers {
    attached: BTreeMap<SessionId, BTreeSet<ClientId>>,
    without_images: BTreeSet<ClientId>,
}

impl ImageViewers {
    fn lock(&self) -> MutexGuard<'_, Viewers> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn attached(&self, session: SessionId, client: ClientId) {
        self.lock()
            .attached
            .entry(session)
            .or_default()
            .insert(client);
    }

    /// What the client reported stays: a retarget ends one attachment and begins another.
    pub(super) fn detached(&self, session: SessionId, client: ClientId) {
        let mut viewers = self.lock();
        if let Some(clients) = viewers.attached.get_mut(&session) {
            clients.remove(&client);
            if clients.is_empty() {
                viewers.attached.remove(&session);
            }
        }
    }

    /// `client` shows images, or it does not. Reports of clients no longer attached are dropped.
    pub(crate) fn report(&self, client: ClientId, shown: bool) {
        let mut viewers = self.lock();
        let Viewers {
            attached,
            without_images,
        } = &mut *viewers;
        without_images.retain(|client| attached.values().any(|clients| clients.contains(client)));
        if shown {
            without_images.remove(&client);
        } else {
            without_images.insert(client);
        }
    }

    /// Whether images of `session` may be seen: always, unless clients are attached to it and
    /// all of them reported that they show none.
    #[cfg(any(test, feature = "image-registry"))]
    pub(super) fn may_see(&self, session: SessionId) -> bool {
        let viewers = self.lock();
        viewers.attached.get(&session).is_none_or(|clients| {
            clients
                .iter()
                .any(|client| !viewers.without_images.contains(client))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_may_be_seen_unless_every_client_reported_that_it_shows_none() {
        let id = |value| switchy_uuid::Uuid::from_u128(value);
        let (session, other) = (SessionId(id(1)), SessionId(id(2)));
        let (plain, kitty) = (ClientId(id(3)), ClientId(id(4)));
        let viewers = ImageViewers::default();
        assert!(viewers.may_see(session), "nobody is attached");
        viewers.attached(session, plain);
        assert!(viewers.may_see(session), "its detection still runs");
        viewers.report(plain, false);
        assert!(!viewers.may_see(session));
        assert!(viewers.may_see(other));
        viewers.attached(session, kitty);
        assert!(viewers.may_see(session), "one that reported nothing");
        viewers.report(kitty, true);
        assert!(viewers.may_see(session));
        viewers.detached(session, kitty);
        assert!(!viewers.may_see(session));

        // Shown another session, whichever attachment ends or begins first.
        viewers.detached(session, plain);
        assert!(viewers.may_see(session));
        viewers.attached(other, plain);
        assert!(!viewers.may_see(other));

        // Reports go with their clients.
        viewers.detached(other, plain);
        viewers.report(kitty, false);
        assert_eq!(viewers.lock().without_images, [kitty].into());
    }
}
