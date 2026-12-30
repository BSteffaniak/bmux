//! Paints words and pictures beside the frames, so that no frame waits long for them.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// How long something is kept that no frame shows, in seconds.
const KEPT: f32 = 12.0;

/// How long something takes to appear that was not there in time, in seconds.
pub const APPEARS: f32 = 0.25;

struct Wanted<K, W> {
    key: K,
    work: W,
    /// The last frame that wanted it, and how many things that frame wanted more.
    frame: u64,
    rank: usize,
}

/// What the frames want painted and what is.
struct Desk<K, W, T> {
    wanted: Vec<Wanted<K, W>>,
    /// What is being painted now.
    busy: Option<K>,
    made: Vec<(K, T)>,
    over: bool,
}

struct Room<K, W, T> {
    desk: Mutex<Desk<K, W, T>>,
    changed: Condvar,
}

impl<K, W, T> Room<K, W, T> {
    /// Where a painter failed, what it was at is just not there.
    fn desk(&self) -> MutexGuard<'_, Desk<K, W, T>> {
        self.desk.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, desk: MutexGuard<'a, Desk<K, W, T>>) -> MutexGuard<'a, Desk<K, W, T>> {
        let waited = self.changed.wait(desk);
        waited.unwrap_or_else(PoisonError::into_inner)
    }
}

struct Painted<T> {
    ink: T,
    /// For how long it has been there, in seconds.
    age: f32,
    /// For how long no frame showed it.
    idle: f32,
}

/// Paints things of one kind on a thread of its own, one after another, and keeps them. `K` names
/// one, `W` is what there is to do for it and `T` what comes of that.
pub struct Painter<K, W, T> {
    room: Arc<Room<K, W, T>>,
    kept: HashMap<K, Painted<T>>,
    frame: u64,
    /// How many things this frame wanted so far.
    asked: usize,
}

impl<K, W, T> Painter<K, W, T>
where
    K: Clone + Eq + Hash + Send + 'static,
    W: Send + 'static,
    T: Clone + Send + 'static,
{
    /// # Panics
    /// The system has no more threads.
    pub fn new(name: &str, does: impl Fn(W) -> T + Send + 'static) -> Self {
        let room = Arc::new(Room {
            desk: Mutex::new(Desk {
                wanted: Vec::new(),
                busy: None,
                made: Vec::new(),
                over: false,
            }),
            changed: Condvar::new(),
        });
        let its = Arc::clone(&room);
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || paint(&its, &does))
            .expect("the system has a thread left");
        Self {
            room,
            kept: HashMap::new(),
            frame: 0,
            asked: 0,
        }
    }

    /// A frame begins, `seconds` after the last one.
    pub fn begin(&mut self, seconds: f32) {
        self.take();
        for painted in self.kept.values_mut() {
            painted.age += seconds;
            painted.idle += seconds;
        }
        self.kept.retain(|_, painted| painted.idle < KEPT);
        self.frame += 1;
        self.asked = 0;
        let frame = self.frame;
        // What the last frame did not want any more need not be painted.
        let mut desk = self.room.desk();
        desk.wanted.retain(|wanted| wanted.frame + 1 >= frame);
        drop(desk);
    }

    /// Keep what was painted meanwhile.
    fn take(&mut self) {
        let made = std::mem::take(&mut self.room.desk().made);
        for (key, ink) in made {
            let (age, idle) = (0.0, 0.0);
            self.kept.insert(key, Painted { ink, age, idle });
        }
    }

    /// What `key` names and for how long it has been there, if it is.
    pub fn kept(&mut self, key: &K) -> Option<(T, f32)> {
        let painted = self.kept.get_mut(key)?;
        painted.idle = 0.0;
        Some((painted.ink.clone(), painted.age))
    }

    /// Like [`Self::kept`], but what is not there is painted soon, things a frame asks for first
    /// before others.
    pub fn get(&mut self, key: &K, work: impl FnOnce() -> W) -> Option<(T, f32)> {
        if let Some(kept) = self.kept(key) {
            return Some(kept);
        }
        let (frame, rank) = (self.frame, self.asked);
        self.asked += 1;
        let mut desk = self.room.desk();
        if let Some(wanted) = desk.wanted.iter_mut().find(|wanted| wanted.key == *key) {
            wanted.frame = frame;
            wanted.rank = rank;
        } else if desk.busy.as_ref() != Some(key) && desk.made.iter().all(|(made, _)| made != key) {
            desk.wanted.push(Wanted {
                key: key.clone(),
                work: work(),
                frame,
                rank,
            });
            drop(desk);
            self.room.changed.notify_all();
        }
        None
    }

    /// Like [`Self::get`], but wait for it until `until`: what comes at once does not flicker.
    pub fn hurry(&mut self, key: &K, until: Instant, work: impl FnOnce() -> W) -> Option<(T, f32)> {
        if let Some(there) = self.get(key, work) {
            return Some(there);
        }
        let mut desk = self.room.desk();
        while desk.made.iter().all(|(made, _)| made != key) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let waited = self.room.changed.wait_timeout(desk, left);
            desk = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
        drop(desk);
        self.take();
        let painted = self.kept.get_mut(key)?;
        // It was there from the beginning, as far as anybody saw.
        painted.age = f32::INFINITY;
        Some((painted.ink.clone(), painted.age))
    }

    /// Whether something is still to come or to appear.
    pub fn pending(&self) -> bool {
        if self.kept.values().any(|painted| painted.age < APPEARS) {
            return true;
        }
        let desk = self.room.desk();
        desk.busy.is_some() || !desk.wanted.is_empty() || !desk.made.is_empty()
    }

    /// Wait until everything wanted so far is painted.
    pub fn finish(&self) {
        let mut desk = self.room.desk();
        while desk.busy.is_some() || !desk.wanted.is_empty() {
            desk = self.room.wait(desk);
        }
    }
}

impl<K, W, T> Drop for Painter<K, W, T> {
    fn drop(&mut self) {
        // It ends by itself after what it is at.
        self.room.desk().over = true;
        self.room.changed.notify_all();
    }
}

fn paint<K: Clone, W, T>(room: &Room<K, W, T>, does: &impl Fn(W) -> T) {
    let mut desk = room.desk();
    while !desk.over {
        let places = 0..desk.wanted.len();
        let first = |at: &usize| {
            let wanted = &desk.wanted[*at];
            (std::cmp::Reverse(wanted.frame), wanted.rank)
        };
        let Some(at) = places.min_by_key(first) else {
            desk = room.wait(desk);
            continue;
        };
        let Wanted { key, work, .. } = desk.wanted.swap_remove(at);
        desk.busy = Some(key.clone());
        drop(desk);
        let ink = does(work);
        desk = room.desk();
        desk.busy = None;
        desk.made.push((key, ink));
        room.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// Paints a letter as itself, each once it is let go on.
    fn painter() -> (
        Painter<char, char, char>,
        mpsc::Sender<()>,
        mpsc::Receiver<char>,
    ) {
        let (go, gone) = mpsc::channel();
        let (tell, told) = mpsc::channel();
        let painter = Painter::new("test painter", move |letter| {
            tell.send(letter).unwrap();
            let _ = gone.recv();
            letter
        });
        (painter, go, told)
    }

    #[test]
    fn what_the_last_frame_wants_most_is_painted_next_and_what_none_wants_never() {
        let (mut painter, go, told) = painter();
        painter.begin(0.0);
        for letter in ['a', 'b', 'c', 'd'] {
            assert!(painter.get(&letter, || letter).is_none());
        }
        assert_eq!(told.recv().unwrap(), 'a');
        for _ in 0..2 {
            painter.begin(0.0);
            for letter in ['d', 'c'] {
                assert!(painter.get(&letter, || letter).is_none());
            }
        }
        drop(go);
        painter.finish();
        assert_eq!(told.try_iter().collect::<String>(), "dc");
    }

    #[test]
    fn what_was_not_there_in_time_appears_and_what_was_is_just_there() {
        let (mut painter, go, told) = painter();
        painter.begin(0.0);
        let past = Instant::now();
        assert!(painter.hurry(&'a', past, || 'a').is_none());
        assert!(painter.pending());
        assert_eq!(told.recv().unwrap(), 'a');
        go.send(()).unwrap();
        painter.finish();
        painter.begin(0.1);
        assert_eq!(painter.get(&'a', || 'a'), Some(('a', 0.1)));
        assert!(painter.pending(), "it still appears");
        painter.begin(APPEARS);
        assert!(!painter.pending());

        drop(go);
        let soon = Instant::now() + Duration::from_secs(60);
        assert_eq!(
            painter.hurry(&'b', soon, || 'b'),
            Some(('b', f32::INFINITY))
        );
        assert!(!painter.pending());
    }

    #[test]
    fn what_is_not_shown_for_long_is_let_go() {
        let (mut painter, go, _told) = painter();
        drop(go);
        painter.begin(0.0);
        painter.get(&'a', || 'a');
        painter.finish();
        painter.begin(1.0);
        assert!(painter.kept(&'a').is_some());
        painter.begin(KEPT);
        assert!(painter.kept(&'a').is_none());
    }
}
