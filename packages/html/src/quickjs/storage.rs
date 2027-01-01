//! The storage areas that a document uses.

use std::cell::OnceCell;
use std::sync::Arc;

use bmux_web_api::{StorageEvent, StorageKind};
use bmux_web_fetch::{Url, site::site};

use super::PageHost;
use crate::{StorageArea, StorageUser, StorageWatcher, WebStorage};

/// What a document has open of one storage.
#[derive(Debug, Default)]
struct Opened {
    area: OnceCell<Arc<StorageArea>>,
    watcher: OnceCell<Arc<StorageWatcher>>,
}

/// The storage of a document, opened when it first uses it.
#[derive(Debug, Default)]
pub struct PageStorage {
    local: Opened,
    session: Opened,
}

impl PageStorage {
    const fn of(&self, kind: StorageKind) -> &Opened {
        match kind {
            StorageKind::Local => &self.local,
            StorageKind::Session => &self.session,
        }
    }

    /// Whether other documents changed what this one watches.
    pub fn has_events(&self) -> bool {
        let has = |opened: &Opened| opened.watcher.get().is_some_and(|x| x.has_changes());
        has(&self.local) || has(&self.session)
    }

    pub fn take_events(&self) -> Vec<StorageEvent> {
        let take = |kind| {
            let changes = (self.of(kind).watcher.get()).map_or_default(|watcher| watcher.take());
            changes.into_iter().map(move |change| StorageEvent {
                kind,
                key: change.key,
                old: change.old,
                new: change.new,
                url: change.url,
            })
        };
        take(StorageKind::Local)
            .chain(take(StorageKind::Session))
            .collect()
    }
}

impl PageHost {
    /// The storage that the document uses.
    pub(super) fn storage_area(&self, kind: StorageKind) -> &Arc<StorageArea> {
        self.storage.of(kind).area.get_or_init(|| {
            let storage = match kind {
                StorageKind::Local => &self.hooks.storage,
                StorageKind::Session => &self.hooks.session_storage,
            };
            let alone = WebStorage::in_memory();
            let storage = storage.as_deref().unwrap_or(&alone);
            storage.area_for(
                self.assets.base(),
                &self.origin,
                self.other_site().as_deref(),
            )
        })
    }

    pub(super) fn storage_user(&self, kind: StorageKind) -> StorageUser<'_> {
        StorageUser {
            watcher: (self.storage.of(kind).watcher)
                .get_or_init(|| Arc::new(StorageWatcher::new(self.assets.wake_host()))),
            url: self.assets.base(),
        }
    }

    /// The site of the page, if this is a frame in it and not all around it is of its own site.
    fn other_site(&self) -> Option<String> {
        let site_of = |origin: &str| Url::parse(origin).ok().and_then(|url| site(&url.origin()));
        let own = site_of(&self.origin);
        let is_other = |origin: &String| *origin != self.origin && site_of(origin) != own;
        if !self.ancestors.iter().any(is_other) {
            return None;
        }
        let top = self.ancestors.last()?;
        Some(site_of(top).unwrap_or_else(|| top.clone()))
    }
}
