//! The images' bytes a client keeps, so that one shown again is not sent again.

use std::collections::BTreeMap;
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};
use switchy_uuid::Uuid;

/// Contents kept for images shown again: after a scroll, a zoom, a change of tabs.
const HELD_BYTES: usize = 32 << 20;

/// What the attach loop and the readers of its frozen history hold together.
#[derive(Debug, Default, Clone)]
pub struct HeldImages(Arc<Mutex<Held>>);

impl HeldImages {
    pub fn lock(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Contents fetched, the one used longest ago dropped first.
#[derive(Debug, Default)]
pub struct Held {
    epoch: Uuid,
    contents: BTreeMap<u64, (Arc<[u8]>, u64)>,
    bytes: usize,
    turn: u64,
}

impl Held {
    /// The ids that follow are of `epoch`; those of another one mean nothing in it.
    pub fn enter(&mut self, epoch: Uuid) {
        if self.epoch != epoch {
            *self = Self {
                epoch,
                ..Self::default()
            };
        }
    }

    pub fn get(&mut self, id: u64) -> Option<Arc<[u8]>> {
        self.turn += 1;
        let (bytes, used) = self.contents.get_mut(&id)?;
        *used = self.turn;
        Some(Arc::clone(bytes))
    }

    /// The bytes held of each of `ids` of the server's run `epoch`.
    pub fn get_all(
        &mut self,
        epoch: Uuid,
        ids: impl Iterator<Item = u64>,
    ) -> Vec<Option<Arc<[u8]>>> {
        self.enter(epoch);
        ids.map(|id| self.get(id)).collect()
    }

    pub fn insert(&mut self, id: u64, bytes: &Arc<[u8]>) {
        self.turn += 1;
        let kept = (Arc::clone(bytes), self.turn);
        self.bytes += bytes.len();
        if let Some((replaced, _)) = self.contents.insert(id, kept) {
            self.bytes -= replaced.len();
        }
        while self.bytes > HELD_BYTES {
            let oldest = self.contents.iter().min_by_key(|(_, (_, used))| *used);
            let Some(oldest) = oldest.map(|(id, _)| *id) else {
                break;
            };
            if let Some((dropped, _)) = self.contents.remove(&oldest) {
                self.bytes -= dropped.len();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_contents_are_bounded_and_belong_to_one_epoch() {
        let mut held = Held::default();
        held.enter(Uuid::from_u128(3));
        let bytes: Arc<[u8]> = vec![0; HELD_BYTES / 4].into();
        for id in 0..4 {
            held.insert(id, &bytes);
        }
        assert!(held.get(0).is_some());
        held.insert(4, &bytes);
        assert!(held.get(1).is_none());
        assert!(held.get(0).is_some() && held.get(4).is_some());
        assert_eq!(held.bytes, HELD_BYTES);
        held.enter(Uuid::from_u128(9));
        assert!(held.get(0).is_none());
        assert_eq!(held.bytes, 0);
    }
}
