//! Tests of every operation, on every backend this target has.
//!
//! The [`Heap`] cases are pure Rust and run under Miri (where [`Native`] is also [`Heap`]);
//! cases that need the operating system are gated off Miri.

use crate::backend::Backend;
use crate::{Decommit, Error, Heap, Protection, Reservation, ReservationOptions};

const KIB: usize = 1024;

fn reserve<B: Backend>(options: &ReservationOptions) -> Reservation<B> {
    Reservation::<B>::reserve(options).expect("reserve")
}

fn validation<B: Backend>() {
    let page = B::page_size();
    assert_eq!(
        Reservation::<B>::reserve(&ReservationOptions::new(0)).unwrap_err(),
        Error::InvalidSize
    );
    assert_eq!(
        Reservation::<B>::reserve(&ReservationOptions::new(usize::MAX)).unwrap_err(),
        Error::InvalidSize
    );
    assert_eq!(
        Reservation::<B>::reserve(&ReservationOptions::new(page).granule(page * 3)).unwrap_err(),
        Error::InvalidGranule
    );
    assert_eq!(
        Reservation::<B>::reserve(&ReservationOptions::new(page).granule(page / 2)).unwrap_err(),
        Error::InvalidGranule
    );
    assert_eq!(
        Reservation::<B>::reserve(&ReservationOptions::new(page).alignment(3 * page)).unwrap_err(),
        Error::InvalidAlignment
    );
    // Sizes round up to the granule.
    let r = reserve::<B>(&ReservationOptions::new(page + 1).granule(page * 4));
    assert_eq!(r.size(), page * 4);
    assert_eq!(r.granule(), page * 4);
    assert_eq!(r.committed_bytes(), 0);
}

fn ranges<B: Backend>() {
    let page = B::page_size();
    let mut r = reserve::<B>(&ReservationOptions::new(8 * page).granule(page));
    let granule = r.granule();
    assert_eq!(r.commit(1, granule).unwrap_err(), Error::Misaligned);
    assert_eq!(r.commit(0, granule + 1).unwrap_err(), Error::Misaligned);
    assert_eq!(
        r.commit(0, r.size() + granule).unwrap_err(),
        Error::OutOfRange
    );
    assert_eq!(r.commit(r.size(), granule).unwrap_err(), Error::OutOfRange);
    assert_eq!(
        r.decommit(granule, usize::MAX - granule + 1).unwrap_err(),
        Error::OutOfRange
    );
    // Empty ranges are no-ops, even at the end.
    r.commit(r.size(), 0).unwrap();
    assert!(r.is_committed(r.size(), 0));
    assert!(!r.is_committed(r.size(), 1));
    assert!(!r.is_committed(usize::MAX, 2));
    assert_eq!(r.committed_bytes(), 0);
}

fn commit_decommit_zero<B: Backend>(decommit: Decommit) {
    let mut r = reserve::<B>(
        &ReservationOptions::new(1 << 20)
            .granule(64 * KIB)
            .decommit(decommit),
    );
    let g = r.granule();
    assert!(r.slice(0, 1).is_none());
    r.commit(g, 3 * g).unwrap();
    assert_eq!(r.committed_bytes(), 3 * g);
    assert!(r.is_committed(g, 3 * g));
    assert!(r.is_committed(g + 5, 7));
    assert!(!r.is_committed(0, g + 1));
    assert!(!r.is_committed(g, 3 * g + 1));
    // Fresh memory reads zero.
    assert!(r.slice(g, 3 * g).unwrap().iter().all(|&b| b == 0));
    r.slice_mut(g, 3 * g).unwrap().fill(0xa5);
    // Redundant commit keeps contents.
    r.commit(0, 4 * g).unwrap();
    assert_eq!(r.committed_bytes(), 4 * g);
    assert!(r.slice(g, 3 * g).unwrap().iter().all(|&b| b == 0xa5));
    assert!(r.slice(0, g).unwrap().iter().all(|&b| b == 0));
    assert_eq!(r.committed_runs().collect::<Vec<_>>(), vec![(0, 4 * g)]);
    // Decommit the middle, then the rest including already-decommitted parts.
    r.decommit(g, 2 * g).unwrap();
    assert_eq!(r.committed_bytes(), 2 * g);
    assert_eq!(
        r.committed_runs().collect::<Vec<_>>(),
        vec![(0, g), (3 * g, g)]
    );
    assert!(r.slice(g, 1).is_none());
    assert!(r.slice(3 * g, g).unwrap().iter().all(|&b| b == 0xa5));
    r.decommit(0, r.size()).unwrap();
    assert_eq!(r.committed_bytes(), 0);
    assert_eq!(r.committed_runs().count(), 0);
    r.commit(0, 4 * g).unwrap();
    assert_eq!(r.recommit_reads_zero(), decommit == Decommit::Release);
    if r.recommit_reads_zero() {
        assert!(r.slice(0, 4 * g).unwrap().iter().all(|&b| b == 0));
    }
    // The memory is usable whatever the policy left in it.
    r.slice_mut(0, 4 * g).unwrap().fill(7);
    assert!(r.slice(0, 4 * g).unwrap().iter().all(|&b| b == 7));
}

fn discard_zeroes<B: Backend>() {
    let mut r = reserve::<B>(&ReservationOptions::new(1 << 20).granule(64 * KIB));
    let g = r.granule();
    r.commit(0, 2 * g).unwrap();
    r.slice_mut(0, 2 * g).unwrap().fill(1);
    // Discarding over an uncommitted tail only touches the committed part.
    r.discard(g, 3 * g).unwrap();
    assert_eq!(r.committed_bytes(), 2 * g);
    assert!(r.slice(0, g).unwrap().iter().all(|&b| b == 1));
    assert!(r.slice(g, g).unwrap().iter().all(|&b| b == 0));
    r.slice_mut(g, g).unwrap().fill(2);
    assert!(r.slice(g, g).unwrap().iter().all(|&b| b == 2));
}

fn populate_and_protect<B: Backend>() {
    let mut r = reserve::<B>(&ReservationOptions::new(1 << 20).granule(64 * KIB));
    let g = r.granule();
    r.commit(0, 2 * g).unwrap();
    r.slice_mut(0, 1).unwrap()[0] = 9;
    r.populate(0, 4 * g).unwrap();
    assert_eq!(r.slice(0, 1).unwrap()[0], 9);
    assert!(r.slice(1, 2 * g - 1).unwrap().iter().all(|&b| b == 0));
    // SAFETY: nothing accesses the range until it is read-write again.
    unsafe {
        assert_eq!(
            r.protect(g, 2 * g, Protection::ReadOnly).unwrap_err(),
            Error::NotCommitted
        );
        r.protect(g, g, Protection::ReadOnly).unwrap();
        r.protect(g, 0, Protection::None).unwrap();
        r.protect(g, g, Protection::ReadWrite).unwrap();
    }
    r.slice_mut(g, 1).unwrap()[0] = 3;
}

fn aligned<B: Backend>(align: usize) {
    let r = reserve::<B>(
        &ReservationOptions::new(64 * KIB)
            .alignment(align)
            .guard_size(4 * KIB),
    );
    assert_eq!(r.base().addr().get() % align, 0, "{r:?}");
}

/// Every operation on one backend.
macro_rules! backend_tests {
    ($name:ident, $backend:ty) => {
        mod $name {
            use super::*;

            #[test]
            fn validation() {
                super::validation::<$backend>();
            }

            #[test]
            fn ranges() {
                super::ranges::<$backend>();
            }

            #[test]
            fn commit_decommit_release() {
                commit_decommit_zero::<$backend>(Decommit::Release);
            }

            #[test]
            fn commit_decommit_lazy() {
                commit_decommit_zero::<$backend>(Decommit::Lazy);
            }

            #[test]
            fn discard() {
                discard_zeroes::<$backend>();
            }

            #[test]
            fn populate_protect() {
                populate_and_protect::<$backend>();
            }

            #[test]
            fn alignment() {
                for align in [4 * KIB, 64 * KIB, 1 << 21] {
                    aligned::<$backend>(align);
                }
            }
        }
    };
}

backend_tests!(heap, Heap);
#[cfg(all(any(unix, windows), not(miri), not(target_os = "emscripten")))]
backend_tests!(os, crate::Os);

#[cfg(all(any(unix, windows), not(miri), not(target_os = "emscripten")))]
mod os_only {
    use super::*;
    use crate::Os;

    #[test]
    fn huge_alignment_and_cage() {
        // A 32 GiB cage aligned to 4 GiB costs address space only.
        if usize::BITS < 64 {
            return;
        }
        let options = ReservationOptions::new(32 << 30)
            .alignment(4 << 30)
            .granule(256 * KIB);
        let mut cage = Reservation::<Os>::reserve(&options).unwrap();
        assert_eq!(cage.base().addr().get() % (4 << 30), 0);
        assert_eq!(cage.size(), 32 << 30);
        let last = cage.size() - cage.granule();
        cage.commit(last, cage.granule()).unwrap();
        cage.slice_mut(last, 8).unwrap().copy_from_slice(&[1; 8]);
        cage.decommit(last, cage.granule()).unwrap();
    }

    #[test]
    fn unprotected_mode() {
        let options = ReservationOptions::new(1 << 20)
            .granule(64 * KIB)
            .protect_uncommitted(false)
            .huge_pages(true);
        let mut r = Reservation::<Os>::reserve(&options).unwrap();
        if cfg!(windows) {
            assert!(r.protects_uncommitted());
        }
        let g = r.granule();
        r.commit(0, 2 * g).unwrap();
        r.slice_mut(0, 2 * g).unwrap().fill(4);
        r.decommit(0, g).unwrap();
        r.commit(0, g).unwrap();
        assert!(r.slice(0, g).unwrap().iter().all(|&b| b == 0));
        assert!(r.slice(g, g).unwrap().iter().all(|&b| b == 4));
        r.discard(0, 2 * g).unwrap();
        assert!(r.slice(0, 2 * g).unwrap().iter().all(|&b| b == 0));
    }

    #[test]
    fn page_sizes() {
        let page = crate::page_size();
        assert!(page.is_power_of_two() && page >= 4096);
        let granularity = crate::allocation_granularity();
        assert!(granularity.is_power_of_two() && granularity >= page);
        assert_eq!(
            <Os as Backend>::NAME,
            if cfg!(windows) { "windows" } else { "unix" }
        );
    }

    /// Probes access without faulting: the kernel reports `EFAULT` for an inaccessible
    /// buffer instead of raising a signal.
    #[cfg(unix)]
    mod probe {
        fn pipe() -> [libc::c_int; 2] {
            let mut fds = [0; 2];
            // SAFETY: `fds` has room for two descriptors.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            fds
        }

        fn close(fds: [libc::c_int; 2]) {
            // SAFETY: descriptors this module opened.
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
        }

        /// Whether the byte at `ptr` can be read.
        pub fn readable(ptr: *const u8) -> bool {
            let fds = pipe();
            // SAFETY: the kernel validates `ptr`, returning `EFAULT` if inaccessible.
            let n = unsafe { libc::write(fds[1], ptr.cast(), 1) };
            close(fds);
            n == 1
        }

        /// Whether the byte at `ptr` can be written (writes `b'x'` there if so).
        pub fn writable(ptr: *mut u8) -> bool {
            let fds = pipe();
            // SAFETY: a valid one-byte buffer.
            assert_eq!(unsafe { libc::write(fds[1], b"x".as_ptr().cast(), 1) }, 1);
            // SAFETY: the kernel validates `ptr`, returning `EFAULT` if not writable.
            let n = unsafe { libc::read(fds[0], ptr.cast(), 1) };
            close(fds);
            n == 1
        }
    }

    #[cfg(unix)]
    #[test]
    fn protections_and_guards() {
        use probe::{readable, writable};

        let page = crate::page_size();
        let options = ReservationOptions::new(4 * page).guard_size(page);
        let mut r = Reservation::<Os>::reserve(&options).unwrap();
        assert_eq!(r.guard_size(), page);
        let base = r.as_ptr();
        // SAFETY (pointer arithmetic below): all offsets stay within the guarded mapping.
        let (before, after) = unsafe { (base.sub(1), base.add(r.size())) };
        assert!(!readable(base));
        assert!(!readable(before) && !readable(after));
        r.commit(0, r.size()).unwrap();
        assert!(readable(base) && writable(base));
        // SAFETY: inside the committed range.
        assert!(readable(unsafe { base.add(r.size() - 1) }));
        assert!(
            !readable(before) && !readable(after),
            "guards stay inaccessible"
        );
        // SAFETY: only probed below, through the kernel.
        unsafe { r.protect(page, page, Protection::ReadOnly).unwrap() };
        // SAFETY: inside the range.
        let second = unsafe { base.add(page) };
        assert!(readable(second) && !writable(second));
        // SAFETY: as above.
        unsafe { r.protect(page, page, Protection::None).unwrap() };
        assert!(!readable(second));
        // SAFETY: restored before any access.
        unsafe { r.protect(page, page, Protection::ReadWrite).unwrap() };
        assert!(writable(second));
        r.decommit(0, 2 * page).unwrap();
        assert!(!readable(base) && !readable(second));
        // SAFETY: inside the range.
        assert!(readable(unsafe { base.add(2 * page) }));
        r.commit(0, page).unwrap();
        assert!(writable(base));
    }

    #[cfg(unix)]
    #[test]
    fn unprotected_mode_is_accessible() {
        let options = ReservationOptions::new(1 << 20).protect_uncommitted(false);
        let r = Reservation::<Os>::reserve(&options).unwrap();
        if !r.protects_uncommitted() {
            assert!(probe::readable(r.as_ptr()));
        }
    }

    /// The flags of the kernel's areas between two addresses.
    #[cfg(target_os = "linux")]
    fn flags_between(start: usize, end: usize) -> Vec<String> {
        let all = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut flags = Vec::new();
        let mut is_inside = false;
        for line in all.lines() {
            if let Some(found) = line.strip_prefix("VmFlags:") {
                if is_inside {
                    flags.push(format!("{found} "));
                }
                continue;
            }
            let range = line
                .split(' ')
                .next()
                .and_then(|range| range.split_once('-'));
            let hex = |text: &str| usize::from_str_radix(text, 16).ok();
            if let Some((Some(from), Some(to))) = range.map(|(from, to)| (hex(from), hex(to))) {
                is_inside = from < end && to > start;
            }
        }
        flags
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn core_dumps_leave_it_out() {
        let page = crate::page_size();
        for protect in [true, false] {
            let options = ReservationOptions::new(64 * page)
                .granule(page)
                .alignment(16 * page)
                .guard_size(2 * page)
                .protect_uncommitted(protect);
            let mut r = reserve::<Os>(&options);
            r.commit(0, 8 * page).unwrap();
            r.decommit(2 * page, page).unwrap();
            r.commit(2 * page, page).unwrap();
            let (base, guard) = (r.as_ptr().addr(), r.guard_size());
            let flags = flags_between(base - guard, base + r.size() + guard);
            assert!(flags.len() >= 3, "{flags:?}");
            assert!(flags.iter().all(|all| all.contains(" dd ")), "{flags:?}");
        }
        // It is the same for all, so it splits nothing.
        let options = ReservationOptions::new(64 * page).protect_uncommitted(false);
        let r = reserve::<Os>(&options);
        let base = r.as_ptr().addr();
        if !r.protects_uncommitted() {
            assert_eq!(flags_between(base, base + r.size()).len(), 1);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn decommit_returns_memory() {
        /// Resident bytes of `[ptr, ptr + len)`, from `mincore`.
        fn resident(ptr: *mut u8, len: usize) -> usize {
            let page = crate::page_size();
            let mut vec = vec![0u8; len / page];
            // SAFETY: `vec` has one byte per page of the mapped range.
            assert_eq!(
                unsafe { libc::mincore(ptr.cast(), len, vec.as_mut_ptr()) },
                0
            );
            vec.iter().filter(|&&v| v & 1 == 1).count() * page
        }
        for protect in [true, false] {
            let options = ReservationOptions::new(4 << 20).protect_uncommitted(protect);
            let mut r = Reservation::<Os>::reserve(&options).unwrap();
            let size = r.size();
            r.commit(0, size).unwrap();
            assert_eq!(
                resident(r.as_ptr(), size),
                0,
                "commit charges nothing until touched"
            );
            r.populate(0, size).unwrap();
            assert_eq!(resident(r.as_ptr(), size), size);
            r.decommit(0, size / 2).unwrap();
            assert_eq!(resident(r.as_ptr(), size), size / 2);
            r.discard(size / 2, size / 2).unwrap();
            assert_eq!(resident(r.as_ptr(), size), 0);
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
#[test]
fn freed_blocks_go_back_to_the_system() {
    const BLOCK: usize = 8 * 1024;
    const TOTAL: usize = 64 * 1024 * 1024;
    let resident = || crate::backend::resident().unwrap();
    let mut blocks: Vec<Vec<u8>> = (0..TOTAL / BLOCK).map(|_| vec![1; BLOCK]).collect();
    // The last block stays, so the allocator cannot shrink its heap by itself.
    let last = blocks.pop();
    let full = resident();
    drop(blocks);
    crate::release_free_memory();
    assert!(resident() + TOTAL / 2 < full, "{} of {full}", resident());
    drop(last);

    // A thread's heap shrinks by itself (by the thread's end at the latest, when its cache is
    // freed), however large a block was freed before.
    crate::limit_free_memory(4 << 20);
    drop(std::hint::black_box(vec![1_u8; 24 << 20]));
    let full = std::thread::spawn(move || {
        // Small blocks on both sides: freed, they must not keep the heap from shrinking.
        let before = std::hint::black_box(vec![1_u8; 32]);
        let blocks: Vec<Vec<u8>> = (0..TOTAL / BLOCK).map(|_| vec![1; BLOCK]).collect();
        let after = std::hint::black_box(vec![1_u8; 32]);
        let full = resident();
        drop(blocks);
        drop((before, after));
        full
    })
    .join()
    .unwrap();
    assert!(resident() + TOTAL / 2 < full, "{} of {full}", resident());
}

#[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
#[test]
fn threads_that_touched_much_are_told_from_others() {
    let touched = |bytes: usize| {
        std::thread::spawn(move || {
            let block = std::hint::black_box(vec![1_u8; bytes]);
            drop(block);
            crate::backend::thread_touched().unwrap()
        })
        .join()
        .unwrap()
    };
    assert!(touched(1 << 20) < super::HEAVY_THREAD);
    // (Transparent huge pages take one fault for 512 small ones.)
    if std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
        .is_ok_and(|s| !s.contains("[always]"))
    {
        assert!(touched(super::HEAVY_THREAD) >= super::HEAVY_THREAD);
    }
}
