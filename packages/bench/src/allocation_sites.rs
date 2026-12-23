//! Where the live heap is at its peak: allocation-site attribution for
//! [`CountingAllocator`](crate::allocations::CountingAllocator).
//!
//! An attribution build installs [`SiteAllocator`] as its
//! global allocator, and an attribution run calls [`start`] before the work it studies. From then on every allocation
//! records its call stack (raw return addresses from glibc's `backtrace`, no symbolization), keyed
//! by address so its free finds it again, and every site keeps the bytes and blocks it has live.
//! When the process-wide live total reaches a new high (in steps of half a percent), the per-site
//! totals are copied: [`report`] returns that copy, the live heap by site at its peak, with each
//! site's stack resolved against the executable's symbol table ([`Resolver`]).
//!
//! It is for diagnosis only: capturing a stack costs microseconds per allocation, and the tables
//! (about 150 MiB of address space, mapped directly so they never show up in the counts) live
//! until the process exits. The plain counting allocator never looks at any of this. Linux with glibc only; [`start`] returns `false` elsewhere. Symbols need a
//! build that keeps them (the workspace's `profiling` profile; `release` strips them).

use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether sites are being recorded (set by [`start`], cleared by [`report`]).
static ON: AtomicBool = AtomicBool::new(false);

/// Whether sites are being recorded.
pub(crate) fn recording() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Return addresses recorded per site (the allocator's own frames included).
pub const DEPTH: usize = 24;

/// One site's share of the live heap at its peak.
#[derive(Clone, Debug)]
pub struct SiteBytes {
    /// The stack, innermost first (return addresses; 0 ends a short stack).
    pub frames: [usize; DEPTH],
    /// Bytes this site had live at the peak.
    pub bytes: u64,
    /// Blocks this site had live at the peak.
    pub blocks: u64,
}

/// The live heap by site at its peak.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// Live bytes at the recorded peak (allocations made before [`start`] excluded).
    pub peak_bytes: u64,
    /// Sites with live bytes at the peak, largest first.
    pub sites: Vec<SiteBytes>,
    /// Allocations not tracked because a table was full (their bytes are not in `sites`).
    pub dropped: u64,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod imp {
    use super::{DEPTH, ON, Report, SiteBytes};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Address-table slots (a power of two): live blocks tracked at once.
    const BLOCKS: usize = 1 << 23;
    /// Site-table slots (a power of two): distinct stacks.
    const SITES: usize = 1 << 18;
    /// Return addresses captured (the extra ones are the hook's own frames, dropped).
    const CAPTURE: usize = DEPTH + 2;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Block {
        address: usize,
        size: u32,
        site: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Site {
        hash: u64,
        frames: [usize; DEPTH],
        bytes: u64,
        blocks: u64,
    }

    struct Tables {
        blocks: *mut Block,
        sites: *mut Site,
        /// Per-site `(bytes, blocks)` at the recorded peak.
        peak: *mut (u64, u64),
        used_sites: usize,
        blocks_live: usize,
        live: u64,
        peak_live: u64,
        next_snapshot: u64,
        dropped: u64,
    }

    static LOCK: AtomicBool = AtomicBool::new(false);
    static mut TABLES: Tables = Tables {
        blocks: std::ptr::null_mut(),
        sites: std::ptr::null_mut(),
        peak: std::ptr::null_mut(),
        used_sites: 1,
        blocks_live: 0,
        live: 0,
        peak_live: 0,
        next_snapshot: 0,
        dropped: 0,
    };

    struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            LOCK.store(false, Ordering::Release);
        }
    }

    fn lock() -> Guard {
        while LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            std::hint::spin_loop();
        }
        Guard
    }

    /// The tables, borrowed under the lock.
    #[allow(clippy::mut_from_ref)]
    fn borrow(_guard: &Guard) -> &mut Tables {
        // SAFETY: only reached with `LOCK` held (the guard proves it), so this is the only
        // reference to `TABLES` alive.
        unsafe { &mut *std::ptr::addr_of_mut!(TABLES) }
    }

    /// A table of `count` zeroed `T`s in its own mapping, between two inaccessible guard pages
    /// so the kernel never merges it with a neighbouring mapping (a resident set breakdown can
    /// then leave exactly it out).
    fn map<T>(count: usize) -> *mut T {
        const PAGE: usize = 4096;
        let len = (count * std::mem::size_of::<T>()).div_ceil(PAGE) * PAGE;
        // SAFETY: an anonymous private reservation; the kernel picks the address.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len + 2 * PAGE,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert!(base != libc::MAP_FAILED, "allocation sites: mmap failed");
        // SAFETY: the range lies inside the reservation just made.
        let table = unsafe { base.cast::<u8>().add(PAGE) };
        // SAFETY: as above.
        let made = unsafe { libc::mprotect(table.cast(), len, libc::PROT_READ | libc::PROT_WRITE) };
        assert!(made == 0, "allocation sites: mprotect failed");
        table.cast()
    }

    pub fn start() -> bool {
        let guard = lock();
        let t = borrow(&guard);
        if t.blocks.is_null() {
            t.blocks = map(BLOCKS);
            t.sites = map(SITES);
            t.peak = map(SITES);
        }
        // The first `backtrace` call loads the unwinder (through C `malloc`, not this
        // allocator); do it now rather than inside an allocation.
        let mut warm = [std::ptr::null_mut(); 4];
        // SAFETY: the buffer holds the 4 entries it is told about.
        unsafe { libc::backtrace(warm.as_mut_ptr(), 4) };
        drop(guard);
        ON.store(true, Ordering::Release);
        true
    }

    const fn mix(mut h: u64) -> u64 {
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h
    }

    fn capture() -> ([usize; DEPTH], u64) {
        let mut raw = [std::ptr::null_mut(); CAPTURE];
        #[allow(clippy::cast_possible_wrap, clippy::cast_possible_truncation)]
        // SAFETY: the buffer holds the `CAPTURE` entries it is told about.
        let n = unsafe { libc::backtrace(raw.as_mut_ptr(), CAPTURE as i32) };
        let n = usize::try_from(n).unwrap_or(0);
        let mut frames = [0_usize; DEPTH];
        let mut hash = 0x9e37_79b9_7f4a_7c15_u64;
        // Skip this function and the hook calling it.
        for (slot, ip) in frames.iter_mut().zip(raw.iter().take(n).skip(2)) {
            *slot = *ip as usize;
            hash = mix(hash ^ (*slot as u64));
        }
        (frames, hash | 1)
    }

    fn site_of(t: &mut Tables, frames: &[usize; DEPTH], hash: u64) -> u32 {
        let mask = SITES - 1;
        #[allow(clippy::cast_possible_truncation)]
        let mut i = (hash as usize) & mask;
        loop {
            // SAFETY: `i` is masked into the table, which `start` mapped.
            let site = unsafe { &mut *t.sites.add(i) };
            if site.hash == 0 {
                if t.used_sites >= SITES / 4 * 3 {
                    return 0;
                }
                t.used_sites += 1;
                site.hash = hash;
                site.frames = *frames;
                #[allow(clippy::cast_possible_truncation)]
                return i as u32;
            }
            if site.hash == hash && site.frames == *frames {
                #[allow(clippy::cast_possible_truncation)]
                return i as u32;
            }
            i = (i + 1) & mask;
        }
    }

    fn slot_hash(address: usize) -> usize {
        #[allow(clippy::cast_possible_truncation)]
        let h = mix(address as u64) as usize;
        h & (BLOCKS - 1)
    }

    fn insert(t: &mut Tables, address: usize, size: usize, site: u32) {
        let mask = BLOCKS - 1;
        let mut i = slot_hash(address);
        loop {
            // SAFETY: masked into the mapped table.
            let block = unsafe { &mut *t.blocks.add(i) };
            if block.address == 0 || block.address == address {
                block.address = address;
                block.size = u32::try_from(size).unwrap_or(u32::MAX);
                block.site = site;
                break;
            }
            i = (i + 1) & mask;
        }
        t.blocks_live += 1;
        add(t, site, size as u64);
    }

    /// Removes `address`, returning its size and site, if it is tracked.
    fn remove(t: &mut Tables, address: usize) -> Option<(u64, u32)> {
        let mask = BLOCKS - 1;
        let mut i = slot_hash(address);
        loop {
            // SAFETY: masked into the mapped table.
            let block = unsafe { *t.blocks.add(i) };
            if block.address == 0 {
                return None;
            }
            if block.address == address {
                break;
            }
            i = (i + 1) & mask;
        }
        // SAFETY: as above.
        let found = unsafe { *t.blocks.add(i) };
        // Backward-shift deletion keeps every probe chain unbroken without tombstones.
        let mut hole = i;
        let mut j = i;
        loop {
            j = (j + 1) & mask;
            // SAFETY: as above.
            let next = unsafe { *t.blocks.add(j) };
            if next.address == 0 {
                break;
            }
            let home = slot_hash(next.address);
            // Move `next` into the hole unless its home lies cyclically in (hole, j].
            let stays = if hole <= j {
                hole < home && home <= j
            } else {
                hole < home || home <= j
            };
            if !stays {
                // SAFETY: as above.
                unsafe { *t.blocks.add(hole) = next };
                hole = j;
            }
        }
        // SAFETY: as above.
        unsafe { (*t.blocks.add(hole)).address = 0 };
        let size = u64::from(found.size);
        // SAFETY: a site index from `site_of`, in the mapped table.
        let site = unsafe { &mut *t.sites.add(found.site as usize) };
        site.bytes = site.bytes.saturating_sub(size);
        site.blocks = site.blocks.saturating_sub(1);
        t.live = t.live.saturating_sub(size);
        t.blocks_live -= 1;
        Some((size, found.site))
    }

    fn add(t: &mut Tables, site: u32, size: u64) {
        // SAFETY: a site index from `site_of`, in the mapped table.
        let s = unsafe { &mut *t.sites.add(site as usize) };
        s.bytes += size;
        s.blocks += 1;
        t.live += size;
        if t.live > t.peak_live {
            t.peak_live = t.live;
            if t.live >= t.next_snapshot {
                snapshot(t);
                t.next_snapshot = t.live + (t.live / 200).max(64 * 1024);
            }
        }
    }

    fn snapshot(t: &mut Tables) {
        for i in 0..SITES {
            // SAFETY: `i` is within both mapped tables.
            unsafe {
                let site = &*t.sites.add(i);
                *t.peak.add(i) = (site.bytes, site.blocks);
            }
        }
    }

    pub fn allocated(address: usize, size: usize) {
        let (frames, hash) = capture();
        let guard = lock();
        let t = borrow(&guard);
        if t.blocks_live >= BLOCKS / 4 * 3 {
            t.dropped += 1;
            return;
        }
        let site = site_of(t, &frames, hash);
        insert(t, address, size, site);
    }

    pub fn freed(address: usize) {
        let guard = lock();
        let _ = remove(borrow(&guard), address);
    }

    pub fn moved(old: usize, new: usize, size: usize) {
        let guard = lock();
        let t = borrow(&guard);
        if let Some((_, site)) = remove(t, old) {
            // The site that first allocated the block keeps it as it grows.
            insert(t, new, size, site);
        } else {
            drop(guard);
            allocated(new, size);
        }
    }

    pub fn tables() -> Vec<(usize, usize)> {
        let guard = lock();
        let t = borrow(&guard);
        let ranges = [
            (t.blocks as usize, BLOCKS * std::mem::size_of::<Block>()),
            (t.sites as usize, SITES * std::mem::size_of::<Site>()),
            (t.peak as usize, SITES * std::mem::size_of::<(u64, u64)>()),
        ];
        drop(guard);
        ranges
            .into_iter()
            .filter(|r| r.0 != 0)
            .map(|(start, len)| (start, start + len))
            .collect()
    }

    pub fn report() -> Report {
        // Recording stops first: this allocates, and the hook would wait on the lock held here.
        ON.store(false, Ordering::Release);
        let guard = lock();
        let t = borrow(&guard);
        let mut sites = Vec::new();
        if !t.sites.is_null() {
            for i in 0..SITES {
                // SAFETY: within both mapped tables.
                let (site, (bytes, blocks)) = unsafe { (&*t.sites.add(i), *t.peak.add(i)) };
                if bytes > 0 {
                    sites.push(SiteBytes {
                        frames: site.frames,
                        bytes,
                        blocks,
                    });
                }
            }
        }
        let peak_bytes = t.peak_live;
        let dropped = t.dropped;
        drop(guard);
        sites.sort_by_key(|s| std::cmp::Reverse(s.bytes));
        Report {
            peak_bytes,
            sites,
            dropped,
        }
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
mod imp {
    use super::Report;

    pub const fn start() -> bool {
        false
    }
    pub const fn allocated(_: usize, _: usize) {}
    pub const fn freed(_: usize) {}
    pub const fn moved(_: usize, _: usize, _: usize) {}
    pub fn report() -> Report {
        Report::default()
    }
    pub const fn tables() -> Vec<(usize, usize)> {
        Vec::new()
    }
}

/// Starts recording allocation sites, process-wide, until the process exits. Returns whether
/// this platform supports it (Linux with glibc).
pub fn start() -> bool {
    imp::start()
}

pub(crate) fn allocated(address: *mut u8, size: usize) {
    imp::allocated(address as usize, size);
}

pub(crate) fn freed(address: *mut u8) {
    imp::freed(address as usize);
}

pub(crate) fn moved(old: *mut u8, new: *mut u8, size: usize) {
    imp::moved(old as usize, new as usize, size);
}

/// The address ranges of the recording tables (`start..end`), mapped directly, which a resident
/// set breakdown leaves out.
#[must_use]
pub fn tables() -> Vec<(usize, usize)> {
    imp::tables()
}

/// The live heap by site at its peak since [`start`]. Recording stops.
#[must_use]
pub fn report() -> Report {
    imp::report()
}

/// Resolves return addresses to function names with the running executable's own symbol table
/// (`.symtab`, which the `profiling` profile keeps), demangled. Inlined callees resolve to the
/// function they were inlined into.
pub struct Resolver {
    /// `(start, end, name)` by start, as run-time addresses.
    symbols: Vec<(usize, usize, String)>,
}

impl Resolver {
    /// Reads the executable's symbol table. Empty (every lookup `None`) when it has none or this
    /// is not a Linux ELF executable.
    #[must_use]
    pub fn new() -> Self {
        let mut symbols = Vec::new();
        if let (Ok(bytes), Some(base)) = (std::fs::read("/proc/self/exe"), load_base()) {
            elf_symbols(&bytes, |kind, value, size, name| {
                if kind != 2 {
                    return;
                }
                let start = base + value;
                let name = format!("{:#}", rustc_demangle::demangle(name));
                symbols.push((start, start + size.max(1), name));
            });
        }
        symbols.sort_by_key(|s| s.0);
        Self { symbols }
    }

    /// Whether any symbols were found.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    /// The function containing return address `ip`.
    #[must_use]
    pub fn resolve(&self, ip: usize) -> Option<&str> {
        // A return address points after the call; look up the call itself.
        let at = ip.checked_sub(1)?;
        let i = self.symbols.partition_point(|s| s.0 <= at).checked_sub(1)?;
        let (start, end, name) = &self.symbols[i];
        (*start <= at && at < *end).then_some(name.as_str())
    }
}

impl Default for Resolver {
    fn default() -> Self {
        Self::new()
    }
}

/// Where the executable is mapped (its lowest mapping, offset 0), from `/proc/self/maps`.
fn load_base() -> Option<usize> {
    let exe = std::fs::read_link("/proc/self/exe").ok()?;
    let exe = exe.to_str()?;
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    maps.lines()
        .filter(|line| line.ends_with(exe))
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let range = fields.next()?;
            let _perms = fields.next()?;
            let offset = fields.next()?;
            (usize::from_str_radix(offset, 16).ok()? == 0)
                .then(|| usize::from_str_radix(range.split('-').next()?, 16).ok())
                .flatten()
        })
}

/// Calls `f(kind, value, size, name)` for every function (`kind` 2) and data object (`kind` 1)
/// symbol of a little-endian ELF64 file's `.symtab`, with `value` relative to the file's first
/// loadable segment.
pub(crate) fn elf_symbols(bytes: &[u8], mut f: impl FnMut(u8, usize, usize, &str)) {
    let u16_at = |at: usize| -> Option<usize> {
        Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as usize)
    };
    let u32_at = |at: usize| -> Option<usize> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let u64_at = |at: usize| -> Option<usize> {
        usize::try_from(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?)).ok()
    };
    let mut run = || -> Option<()> {
        // ELF64 (class 2), little-endian (data 1).
        if bytes.get(0..4)? != b"\x7fELF" || *bytes.get(4)? != 2 || *bytes.get(5)? != 1 {
            return None;
        }
        // The lowest PT_LOAD's address: symbol values are relative to it once it is subtracted
        // (0 for a position-independent executable).
        let (phoff, phentsize, phnum) = (u64_at(0x20)?, u16_at(0x36)?, u16_at(0x38)?);
        let mut first_load = None;
        for i in 0..phnum {
            let ph = phoff + i * phentsize;
            if u32_at(ph)? == 1 {
                let vaddr = u64_at(ph + 0x10)?;
                let offset = u64_at(ph + 0x08)?;
                first_load =
                    Some(first_load.map_or(vaddr - offset, |v: usize| v.min(vaddr - offset)));
            }
        }
        let bias = first_load.unwrap_or(0);
        let (shoff, shentsize, shnum) = (u64_at(0x28)?, u16_at(0x3a)?, u16_at(0x3c)?);
        for i in 0..shnum {
            let sh = shoff + i * shentsize;
            if u32_at(sh + 4)? != 2 {
                continue; // not SHT_SYMTAB
            }
            let (offset, size, link, entsize) = (
                u64_at(sh + 0x18)?,
                u64_at(sh + 0x20)?,
                u32_at(sh + 0x28)?,
                u64_at(sh + 0x38)?,
            );
            let strtab = shoff + link * shentsize;
            let (str_offset, str_size) = (u64_at(strtab + 0x18)?, u64_at(strtab + 0x20)?);
            let strings = bytes.get(str_offset..str_offset + str_size)?;
            for s in (offset..offset + size).step_by(entsize.max(1)) {
                let info = *bytes.get(s + 4)?;
                if !matches!(info & 0xf, 1 | 2) {
                    continue; // not STT_OBJECT or STT_FUNC
                }
                let (name, value, sym_size) = (u32_at(s)?, u64_at(s + 8)?, u64_at(s + 16)?);
                if value == 0 {
                    continue;
                }
                let tail = strings.get(name..)?;
                let end = tail.iter().position(|&b| b == 0)?;
                if let Ok(name) = std::str::from_utf8(&tail[..end]) {
                    f(info & 0xf, value - bias, sym_size, name);
                }
            }
        }
        Some(())
    };
    let _ = run();
}

/// The loaded sections (`.text`, `.rodata`, ...) of a little-endian ELF64 file:
/// `(name, address, size)`, addresses relative to its first loadable segment.
#[cfg(target_os = "linux")]
fn elf_sections(bytes: &[u8]) -> Vec<(String, usize, usize)> {
    let u16_at = |at: usize| -> Option<usize> {
        Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as usize)
    };
    let u64_at = |at: usize| -> Option<usize> {
        usize::try_from(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?)).ok()
    };
    let u32_at = |at: usize| -> Option<usize> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let mut out = Vec::new();
    let mut run = || -> Option<()> {
        if bytes.get(0..4)? != b"\x7fELF" || *bytes.get(4)? != 2 || *bytes.get(5)? != 1 {
            return None;
        }
        let (shoff, shentsize, shnum, shstrndx) =
            (u64_at(0x28)?, u16_at(0x3a)?, u16_at(0x3c)?, u16_at(0x3e)?);
        let names_at = u64_at(shoff + shstrndx * shentsize + 0x18)?;
        for i in 0..shnum {
            let sh = shoff + i * shentsize;
            // SHF_ALLOC: in memory at run time.
            if u64_at(sh + 8)? & 2 == 0 {
                continue;
            }
            let tail = bytes.get(names_at + u32_at(sh)?..)?;
            let end = tail.iter().position(|&b| b == 0)?;
            let name = String::from_utf8_lossy(&tail[..end]).into_owned();
            out.push((name, u64_at(sh + 0x10)?, u64_at(sh + 0x20)?));
        }
        Some(())
    };
    let _ = run();
    out
}

/// The running executable's pages that are resident, by section and by the crate whose code or
/// data occupies them (`/proc/self/pagemap` over its mappings; Linux only, empty elsewhere), and
/// the linked size of each module's symbols for comparison.
#[derive(Clone, Debug, Default)]
pub struct ResidentImage {
    /// Resident bytes by section, largest first.
    pub sections: Vec<(String, u64)>,
    /// Resident bytes of `.text` and `.rodata`-like sections by owning crate (each page split by
    /// the symbols on it; bytes between symbols go to `(no symbol)`), largest first.
    pub crates: Vec<(String, u64)>,
    /// The same by crate and top-level module (`bmux_js::compiler`), largest first.
    pub modules: Vec<(String, u64)>,
    /// Linked bytes of each crate and top-level module's symbols (functions and data), resident
    /// or not, largest first.
    pub linked: Vec<(String, u64)>,
}

impl ResidentImage {
    /// Reads which of the executable's pages are resident now.
    #[must_use]
    pub fn read() -> Self {
        imp_resident()
    }
}

#[cfg(target_os = "linux")]
fn imp_resident() -> ResidentImage {
    use std::collections::BTreeMap;
    const PAGE: usize = 4096;
    let (Ok(bytes), Some(base)) = (std::fs::read("/proc/self/exe"), load_base()) else {
        return ResidentImage::default();
    };
    let Ok(exe) = std::fs::read_link("/proc/self/exe") else {
        return ResidentImage::default();
    };
    let exe = exe.to_string_lossy().into_owned();
    // Resident page addresses of every mapping of the executable.
    let mut resident = Vec::new();
    let pagemap = std::fs::File::open("/proc/self/pagemap").ok();
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    for line in maps.lines().filter(|l| l.ends_with(exe.as_str())) {
        let Some((start, end)) = line
            .split_whitespace()
            .next()
            .and_then(|r| r.split_once('-'))
        else {
            continue;
        };
        let (Ok(start), Ok(end)) = (
            usize::from_str_radix(start, 16),
            usize::from_str_radix(end, 16),
        ) else {
            continue;
        };
        // Mapped into this process (`/proc/self/pagemap`'s present bit), not merely in the
        // page cache as `mincore` reports: a cached binary is wholly "resident" to `mincore`.
        let pages = (end - start) / PAGE;
        let mut entries = vec![0_u8; pages * 8];
        let read = pagemap.as_ref().is_some_and(|f| {
            std::os::unix::fs::FileExt::read_exact_at(f, &mut entries, (start / PAGE * 8) as u64)
                .is_ok()
        });
        if read {
            resident.extend(
                entries
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e[7] & 0x80 != 0)
                    .map(|(i, _)| start + i * PAGE),
            );
        }
    }
    let mut sections = BTreeMap::<String, u64>::new();
    let section_list: Vec<(String, usize, usize)> = elf_sections(&bytes)
        .into_iter()
        .map(|(name, addr, size)| (name, base + addr, size))
        .collect();
    let mut symbols = Vec::new();
    elf_symbols(&bytes, |_, value, size, name| {
        if size > 0 {
            let demangled = format!("{:#}", rustc_demangle::demangle(name));
            symbols.push((
                base + value,
                base + value + size,
                fold::module(&demangled, 1),
                fold::module(&demangled, 2),
            ));
        }
    });
    symbols.sort_by_key(|s| s.0);
    symbols.dedup_by_key(|s| s.0);
    let mut linked = BTreeMap::<String, u64>::new();
    for (start, stop, _, module) in &symbols {
        let label = if module.is_empty() {
            "(unnamed)"
        } else {
            module.as_str()
        };
        *linked.entry(label.to_string()).or_default() += (stop - start) as u64;
    }
    // The largest symbol size bounds how far back an overlapping symbol can start.
    let longest = symbols.iter().map(|s| s.1 - s.0).max().unwrap_or(0);
    let mut crates = BTreeMap::<String, u64>::new();
    let mut modules = BTreeMap::<String, u64>::new();
    for &page in &resident {
        let end = page + PAGE;
        let mut placed = 0_usize;
        let mut sectioned = false;
        for (name, start, size) in &section_list {
            let overlap = end.min(start + size).saturating_sub(page.max(*start));
            if overlap > 0 {
                sectioned = true;
                *sections.entry(name.clone()).or_default() += overlap as u64;
            }
        }
        if !sectioned {
            *sections
                .entry("(headers and padding)".to_string())
                .or_default() += PAGE as u64;
        }
        let from = symbols.partition_point(|s| s.0 + longest < page);
        for (start, stop, crate_name, module) in symbols[from..].iter().take_while(|s| s.0 < end) {
            let overlap = end.min(*stop).saturating_sub(page.max(*start));
            if overlap > 0 {
                placed += overlap;
                let label = |s: &str| {
                    if s.is_empty() {
                        "(unnamed)".to_string()
                    } else {
                        s.to_string()
                    }
                };
                *crates.entry(label(crate_name)).or_default() += overlap as u64;
                *modules.entry(label(module)).or_default() += overlap as u64;
            }
        }
        let unplaced = PAGE.saturating_sub(placed) as u64;
        *crates.entry("(no symbol)".to_string()).or_default() += unplaced;
        *modules.entry("(no symbol)".to_string()).or_default() += unplaced;
    }
    let sort = |map: BTreeMap<String, u64>| {
        let mut v: Vec<(String, u64)> = map.into_iter().collect();
        v.sort_by_key(|r| std::cmp::Reverse(r.1));
        v
    };
    ResidentImage {
        sections: sort(sections),
        crates: sort(crates),
        modules: sort(modules),
        linked: sort(linked),
    }
}

#[cfg(not(target_os = "linux"))]
fn imp_resident() -> ResidentImage {
    ResidentImage::default()
}

/// The live heap's owners, folded: for each site the first frame outside the allocator, the
/// standard library and collection crates, named by its crate and module path.
pub mod fold {
    /// Frames that are never an owner: the allocator, the standard library, generic collection
    /// and hashing crates, and this crate.
    const PLUMBING: &[&str] = &[
        "alloc::",
        "core::",
        "std::",
        "hashbrown::",
        "smallvec::",
        "bmux_bench::",
        "__rust",
        "__rdl",
        "__rg",
        "_start",
        "__libc",
        "backtrace",
    ];

    /// The path a frame's name starts with: `<bmux_js::heap::Heap>::alloc` and
    /// `<bmux_js::value::Val as core::clone::Clone>::clone` both name `bmux_js::heap::...`
    /// / `bmux_js::value::...` (the implementing type, not the trait).
    #[must_use]
    pub fn path(name: &str) -> String {
        let name = name.trim_start_matches("&mut ").trim_start_matches('&');
        let (head, tail) = if let Some(inner) = name.strip_prefix('<') {
            // `<Type as Trait>::rest` or `<Type>::rest`: the type, then the rest.
            let mut depth = 1_usize;
            let mut end = inner.len();
            for (i, c) in inner.char_indices() {
                match c {
                    '<' => depth += 1,
                    '>' => {
                        depth -= 1;
                        if depth == 0 {
                            end = i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let qualified = &inner[..end];
            let own = qualified.split(" as ").next().unwrap_or(qualified);
            (path(own), inner.get(end + 1..).unwrap_or(""))
        } else {
            let end = name.find([' ', '<', '(']).unwrap_or(name.len());
            (name[..end].to_string(), name.get(end..).unwrap_or(""))
        };
        // The method after a qualified type (`::emit`), generics dropped.
        let mut out = head;
        let mut rest = tail;
        while let Some(more) = rest.strip_prefix("::") {
            let end = more.find(['<', ' ', '(']).unwrap_or(more.len());
            let segment = &more[..end];
            if segment.is_empty() {
                break;
            }
            out.push_str("::");
            out.push_str(segment);
            rest = &more[end..];
            if let Some(skip) = rest.strip_prefix('<') {
                let mut depth = 1_usize;
                let mut at = skip.len();
                for (i, c) in skip.char_indices() {
                    match c {
                        '<' => depth += 1,
                        '>' => {
                            depth -= 1;
                            if depth == 0 {
                                at = i + 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                rest = &skip[at..];
            }
        }
        out
    }

    /// Whether a frame belongs to the plumbing every allocation passes through.
    #[must_use]
    pub fn is_plumbing(name: &str) -> bool {
        let p = path(name);
        p.is_empty() || PLUMBING.iter().any(|prefix| p.starts_with(prefix))
    }

    /// The first `segments` lowercase (module) path segments of a frame's path:
    /// `bmux_js::heap::space::Space::grow` with 2 is `bmux_js::heap`.
    #[must_use]
    pub fn module(name: &str, segments: usize) -> String {
        let mut out = Vec::new();
        let path = path(name);
        for segment in path.split("::") {
            if out.len() == segments
                || segment.is_empty()
                || !segment.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            {
                break;
            }
            out.push(segment);
        }
        out.join("::")
    }

    /// The index of a stack's owning frame among `names` (innermost first): the first frame that
    /// is not plumbing.
    #[must_use]
    pub fn owner<S: AsRef<str>>(names: &[Option<S>]) -> Option<usize> {
        names
            .iter()
            .position(|n| n.as_ref().is_some_and(|n| !is_plumbing(n.as_ref())))
    }
}

/// [`CountingAllocator`](crate::allocations::CountingAllocator) that can also record allocation sites
/// ([`start`]): a separate type, so the counting allocator of every other
/// bench pays nothing for it. A bench installs it only in a build made for attribution.
pub struct SiteAllocator;

// SAFETY: as `CountingAllocator`'s; the site tables are separate mappings, never these blocks.
unsafe impl GlobalAlloc for SiteAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc`'s contract for `layout`.
        let pointer = unsafe { crate::allocations::CountingAllocator.alloc(layout) };
        if !pointer.is_null() && recording() {
            allocated(pointer, layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc_zeroed`'s contract for `layout`.
        let pointer = unsafe { crate::allocations::CountingAllocator.alloc_zeroed(layout) };
        if !pointer.is_null() && recording() {
            allocated(pointer, layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the caller passes a pointer this allocator returned, with its layout.
        unsafe { crate::allocations::CountingAllocator.dealloc(pointer, layout) };
        if recording() {
            freed(pointer);
        }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller upholds `realloc`'s contract for `pointer`, `layout`, `new_size`.
        let next =
            unsafe { crate::allocations::CountingAllocator.realloc(pointer, layout, new_size) };
        if !next.is_null() && recording() {
            moved(pointer, next, new_size);
        }
        next
    }
}
