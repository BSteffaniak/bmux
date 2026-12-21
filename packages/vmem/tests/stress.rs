//! Random commit / decommit / discard / write patterns checked against a model of committed
//! state and contents, on every backend and policy.

use bmux_vmem::{Backend, Decommit, Heap, Native, Reservation, ReservationOptions};

/// A tiny deterministic generator (xorshift).
struct Rng(u64);

impl Rng {
    const fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    #[allow(clippy::cast_possible_truncation)] // Bounded by `n`.
    const fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// What a granule's first and last bytes may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Contents {
    /// Exactly this byte.
    Known(u8),
    /// This byte or zero (after a lazy decommit and recommit).
    OldOrZero(u8),
}

#[derive(Clone, Copy, Debug)]
struct Granule {
    committed: bool,
    contents: Contents,
}

fn run<B: Backend>(seed: u64, decommit: Decommit, protect: bool, rounds: usize) {
    const GRANULES: usize = 96;
    let page = Reservation::<B>::reserve(&ReservationOptions::new(1))
        .unwrap()
        .page_size();
    let options = ReservationOptions::new(GRANULES * page)
        .granule(page)
        .decommit(decommit)
        .protect_uncommitted(protect);
    let mut r = Reservation::<B>::reserve(&options).unwrap();
    let g = r.granule();
    let mut model = [Granule {
        committed: false,
        contents: Contents::Known(0),
    }; GRANULES];
    let mut rng = Rng(seed);
    for _ in 0..rounds {
        let a = rng.below(GRANULES + 1);
        let b = rng.below(GRANULES + 1);
        let (start, end) = (a.min(b), a.max(b));
        match rng.below(5) {
            0 => {
                r.commit(start * g, (end - start) * g).unwrap();
                for granule in &mut model[start..end] {
                    granule.committed = true;
                }
            }
            1 => {
                r.decommit(start * g, (end - start) * g).unwrap();
                for granule in &mut model[start..end] {
                    if granule.committed {
                        granule.committed = false;
                        granule.contents = match (decommit, granule.contents) {
                            (Decommit::Release, _) => Contents::Known(0),
                            (Decommit::Lazy, Contents::Known(0)) => Contents::Known(0),
                            (Decommit::Lazy, Contents::Known(v) | Contents::OldOrZero(v)) => {
                                Contents::OldOrZero(v)
                            }
                        };
                    }
                }
            }
            2 => {
                r.discard(start * g, (end - start) * g).unwrap();
                for granule in &mut model[start..end] {
                    if granule.committed {
                        granule.contents = Contents::Known(0);
                    }
                }
            }
            _ => {
                // Write a stamp to every committed granule in the range.
                #[allow(clippy::cast_possible_truncation)] // A byte stamp.
                let stamp = (rng.next() as u8) | 1;
                for (index, granule) in model.iter_mut().enumerate().take(end).skip(start) {
                    if granule.committed {
                        let bytes = r.slice_mut(index * g, g).unwrap();
                        bytes[0] = stamp;
                        bytes[g - 1] = stamp;
                        granule.contents = Contents::Known(stamp);
                    }
                }
            }
        }
        // Check the whole reservation against the model.
        let mut committed = 0;
        for (index, granule) in model.iter().enumerate() {
            assert_eq!(
                r.is_committed(index * g, g),
                granule.committed,
                "granule {index}"
            );
            if !granule.committed {
                assert!(r.slice(index * g, 1).is_none());
                continue;
            }
            committed += g;
            let bytes = r.slice(index * g, g).unwrap();
            for byte in [bytes[0], bytes[g - 1]] {
                match granule.contents {
                    Contents::Known(v) => assert_eq!(byte, v, "granule {index}"),
                    Contents::OldOrZero(v) => assert!(byte == v || byte == 0, "granule {index}"),
                }
            }
        }
        assert_eq!(r.committed_bytes(), committed);
        let runs: usize = r.committed_runs().map(|(_, len)| len).sum();
        assert_eq!(runs, committed);
    }
}

fn rounds() -> usize {
    if cfg!(miri) { 60 } else { 4_000 }
}

#[test]
fn native_release_protected() {
    run::<Native>(1, Decommit::Release, true, rounds());
}

#[test]
fn native_lazy_protected() {
    run::<Native>(2, Decommit::Lazy, true, rounds());
}

#[test]
fn native_release_unprotected() {
    run::<Native>(3, Decommit::Release, false, rounds());
}

#[test]
fn native_lazy_unprotected() {
    run::<Native>(4, Decommit::Lazy, false, rounds());
}

#[test]
fn heap_release() {
    run::<Heap>(5, Decommit::Release, true, rounds());
}

#[test]
fn heap_lazy() {
    run::<Heap>(6, Decommit::Lazy, true, rounds());
}
