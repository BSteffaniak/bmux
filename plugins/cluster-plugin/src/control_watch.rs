//! Control state pushed to watching connections (`cluster-control-watch`).
//!
//! A connection that watches is woken when consensus applies a new control revision; when the
//! host can send it a message, it is sent the revision (`CONTROL_APPLIED_KIND`) and then reads
//! what it needs. Like frames, nothing is queued: a connection that falls behind is sent the
//! latest revision once.

use std::collections::BTreeMap;
use switchy_thread::sync::atomic::{AtomicU64, Ordering};
use switchy_thread::sync::{Arc, Mutex, OnceLock, PoisonError};

use bmux_plugin_sdk::WireEventSink;

/// Who watches, and the revision each was last sent.
#[derive(Default)]
pub struct ControlWatch {
    subscribers: Mutex<BTreeMap<switchy_uuid::Uuid, u64>>,
    /// The latest applied control revision the watcher saw.
    revision: AtomicU64,
    /// The task following consensus, once started.
    watcher: Mutex<Option<bmux_plugin_sdk::rt::JoinHandle<()>>>,
    /// Whether the pull source is registered with the host (false when it cannot push).
    registered: OnceLock<bool>,
}

impl Drop for ControlWatch {
    fn drop(&mut self) {
        if let Some(watcher) = self
            .watcher
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            watcher.abort();
        }
    }
}

impl ControlWatch {
    /// Watch (or, with `enabled` false, stop watching) for `client`; returns the revision
    /// applied now. The client is sent each later one.
    ///
    /// # Errors
    ///
    /// The host cannot push to clients, the control state cannot be read, or there is no host
    /// runtime to follow consensus on.
    pub fn watch(
        self: &Arc<Self>,
        client: switchy_uuid::Uuid,
        enabled: bool,
        node: &crate::consensus_runtime::ConsensusNode,
        sink: Option<Arc<dyn WireEventSink>>,
    ) -> Result<u64, String> {
        let revision = node.control_revision();
        self.revision.fetch_max(revision, Ordering::SeqCst);
        if !enabled {
            self.subscribers().remove(&client);
            return Ok(revision);
        }
        let sink = sink.ok_or_else(|| "the host cannot push to clients".to_string())?;
        if !self.register(&sink) {
            return Err("the host refused the control watch source".to_string());
        }
        self.subscribers().insert(client, revision);
        self.follow(node, sink)?;
        Ok(revision)
    }

    fn subscribers(
        &self,
    ) -> switchy_thread::sync::MutexGuard<'_, BTreeMap<switchy_uuid::Uuid, u64>> {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn register(self: &Arc<Self>, sink: &Arc<dyn WireEventSink>) -> bool {
        *self.registered.get_or_init(|| {
            let watch = Arc::downgrade(self);
            sink.register_pull_source(
                bmux_cluster_plugin_api::CONTROL_APPLIED_KIND.to_string(),
                Arc::new(move |client| watch.upgrade().and_then(|watch| watch.pull(client))),
            )
            .is_ok()
        })
    }

    /// Start following consensus, once: when the applied control revision advances, wake
    /// the watchers.
    fn follow(
        self: &Arc<Self>,
        node: &crate::consensus_runtime::ConsensusNode,
        sink: Arc<dyn WireEventSink>,
    ) -> Result<(), String> {
        let mut watcher = self.watcher.lock().unwrap_or_else(PoisonError::into_inner);
        if watcher.as_ref().is_some_and(|task| !task.is_finished()) {
            return Ok(());
        }
        if !bmux_plugin_sdk::rt::runtime_available() {
            return Err("following consensus needs the host runtime".to_string());
        }
        let watch = Arc::downgrade(self);
        let node = node.clone();
        let task = bmux_plugin_sdk::rt::spawn_named("bmux-cluster-control-watch", async move {
            let mut revisions = node.revision_watch();
            drop(node);
            while revisions.changed().await.is_ok() {
                let revision = *revisions.borrow_and_update();
                let Some(watch) = watch.upgrade() else {
                    return;
                };
                if watch.revision.fetch_max(revision, Ordering::SeqCst) < revision {
                    watch.wake_all(sink.as_ref());
                }
            }
        });
        *watcher = Some(task);
        drop(watcher);
        Ok(())
    }

    /// Wake every watcher; one that cannot be woken (disconnected) stops watching.
    fn wake_all(&self, sink: &dyn WireEventSink) {
        let clients: Vec<switchy_uuid::Uuid> = self.subscribers().keys().copied().collect();
        for client in clients {
            if sink.wake(client).is_err() {
                self.subscribers().remove(&client);
            }
        }
    }

    /// The host can send to `client`: the revision, if newer than the one it was last sent.
    fn pull(&self, client: switchy_uuid::Uuid) -> Option<Vec<u8>> {
        let revision = self.revision.load(Ordering::SeqCst);
        let mut subscribers = self.subscribers();
        let sent = subscribers.get_mut(&client)?;
        if *sent >= revision {
            return None;
        }
        *sent = revision;
        drop(subscribers);
        bmux_ipc::encode(&revision).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A watcher is sent a revision once, only when newer than what it was sent, and one that
    /// stopped watching is sent nothing.
    #[test]
    fn watchers_are_sent_each_newer_revision_once() {
        let watch = ControlWatch::default();
        let (client, other) = (switchy_uuid::Uuid::new_v4(), switchy_uuid::Uuid::new_v4());
        watch.subscribers().insert(client, 3);
        watch.revision.store(3, Ordering::SeqCst);
        assert_eq!(watch.pull(client), None, "nothing newer yet");
        watch.revision.store(5, Ordering::SeqCst);
        assert_eq!(watch.pull(client), Some(bmux_ipc::encode(&5_u64).unwrap()));
        assert_eq!(watch.pull(client), None, "sent once");
        assert_eq!(watch.pull(other), None, "not watching");
    }
}
