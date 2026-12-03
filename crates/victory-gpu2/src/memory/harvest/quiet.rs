//! Quiet chunks (`VICTORY_QUIET=1`, off unless set; the time-complexity review, digest 63): step 1 asks write
//! watching about every watched page at every harvest (~13 GB a frame at the house) to find ~1,800 written pages,
//! ~125 MB of 2 MiB chunks. A chunk of private watched memory that every look found clean for [`clean_scans`]
//! harvests in a row is made **quiet**: read-only, and left out of step 1. The title's first write to it faults;
//! the handler wakes it (read-write, back in step 1) and the write goes again, setting its write-watch bit, so
//! the next harvest's step 1 finds the page as before. Step 1's cost goes from the watched extent to the hot one.
//!
//! What holds (each named where it is made, tested in `tests`):
//! - **Nothing written is missed.** A chunk is put in the quiet set *before* it is protected (a write that faults
//!   at once finds it there), and its write watch is asked again *after* the protection, without reset: a write
//!   made before the protection and not harvested yet shows there, and the chunk stays hot
//!   ([`super::Os::quiet_private`], the same order as `seal_private`). Afterwards every write faults, and a
//!   fault wakes the chunk before the write lands.
//! - **A write the handler wakes for lands before the batch it belongs to asks for its harvest** (program order on
//!   the writing thread): that harvest finds the chunk hot and the page written. Writes on other threads have the
//!   same (no) ordering as before.
//! - **Writes that do not fault into us** wake the chunk first: the kernel's (`memory::kernel_writing`,
//!   `writing`, `title_memory_written`), and anything about to change the mapping (`title_memory_freeing`,
//!   `unmapping`, `splitting`); after a change (`allocated`, `freed`, `remapped`) the chunk is dropped from the
//!   set.
//! - **No card tile in a quiet chunk** (seals of private tiles are protections of their own): a chunk holding one
//!   is not made quiet, and a tile declared card-written wakes its chunk (`Spine::card_writes`).
//! - **A safety net**: every [`NET_EVERY`] harvests each quiet chunk's write watch is asked (no reset) before step
//!   1; a chunk found written was missed (counted `rv_quiet_miss`, must stay 0) and is woken, so this harvest's
//!   step 1 takes it.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The chunk: 2 MiB of title address, aligned.
pub(crate) const CHUNK: u64 = 2 << 20;

/// Harvests in a row that must find a chunk clean (looked at whole) before it is made quiet: `VICTORY_QUIET_AFTER`
/// (1-1000), else 8 (~1/4 frame at the house). At 64 (~2 frames) almost nothing went quiet after the house's load:
/// its writes come round to ~140 chunks every couple of frames (run `tc-qc2-on-a`); a chunk made quiet and
/// written again costs one fault and one protection (digest 63).
pub(crate) fn clean_scans() -> u16 {
    #[cfg(test)]
    if let Some(v) = TEST_AFTER.with(|c| c.get()) {
        return v;
    }
    static N: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_QUIET_AFTER").ok().and_then(|v| v.trim().parse::<u16>().ok()).filter(|n| (1..=1000).contains(n)).unwrap_or(8))
}

/// Harvests between two safety-net looks at the quiet chunks.
pub(crate) const NET_EVERY: u64 = 256;

/// Whether quiet chunks are on (`VICTORY_QUIET=1`; read once).
pub(crate) fn on() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST.with(|c| c.get()) {
        return v;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_QUIET").is_ok_and(|v| v.trim() == "1"))
}

#[cfg(test)]
std::thread_local! {
    /// A test's choice of [`on`] on this thread (None: the setting).
    pub(crate) static TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// A test's choice of [`clean_scans`] on this thread (None: the setting).
    pub(crate) static TEST_AFTER: std::cell::Cell<Option<u16>> = const { std::cell::Cell::new(None) };
}

/// The quiet set and the clean streaks. A leaf lock: nothing else is taken while it is held but the platform's
/// protection calls.
#[derive(Default)]
pub(crate) struct Quiet {
    map: Mutex<Map>,
    /// Quiet chunks now (read without the lock: 0, nothing to look up).
    n: AtomicUsize,
}

#[derive(Default)]
struct Map {
    /// Quiet chunks, by chunk number (address / [`CHUNK`]).
    quiet: HashSet<u64>,
    /// Hot chunks' clean looks in a row.
    clean: HashMap<u64, u16>,
    /// Chunks that reached [`clean_scans`] this harvest, to be made quiet after step 1.
    due: Vec<u64>,
}

impl Quiet {
    pub(crate) fn count(&self) -> usize {
        self.n.load(Ordering::Acquire)
    }

    fn map(&self) -> std::sync::MutexGuard<'_, Map> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The parts of `[at, at + len)` outside quiet chunks, rising.
    pub(crate) fn pieces(&self, at: u64, len: u64) -> Vec<(u64, u64)> {
        if self.count() == 0 {
            return vec![(at, len)];
        }
        let m = self.map();
        let end = at + len;
        let mut out: Vec<(u64, u64)> = Vec::new();
        let mut a = at;
        while a < end {
            let c = a / CHUNK;
            let to = ((c + 1) * CHUNK).min(end);
            if !m.quiet.contains(&c) {
                match out.last_mut() {
                    Some(last) if last.0 + last.1 == a => last.1 += to - a,
                    _ => out.push((a, to - a)),
                }
            }
            a = to;
        }
        out
    }

    /// Step 1's look at chunk `c` this pass: `written` (a page found written, or write watching failed there)
    /// starts its streak again; else `whole` (every watched tile of it looked at) counts a clean look; a look at
    /// part of it leaves the streak as it was.
    pub(crate) fn note_chunk(&self, c: u64, written: bool, whole: bool) {
        if !written && !whole {
            return;
        }
        let mut m = self.map();
        if written {
            m.clean.remove(&c);
            return;
        }
        let n = m.clean.entry(c).or_insert(0);
        *n = n.saturating_add(1);
        if *n == clean_scans() {
            m.due.push(c);
        }
    }

    /// The chunks due to be made quiet (taken).
    pub(crate) fn take_due(&self) -> Vec<u64> {
        std::mem::take(&mut self.map().due)
    }

    /// Makes chunk `c` quiet if `quiet_private` says it can be: put in the set first, then protected and its
    /// write watch asked; taken out again if not. Whether it is quiet now.
    pub(crate) fn make(&self, c: u64, quiet_private: impl FnOnce(u64, u64) -> super::PrivateSeal) -> bool {
        let mut m = self.map();
        m.clean.remove(&c);
        if !m.quiet.insert(c) {
            return true;
        }
        self.n.fetch_add(1, Ordering::AcqRel);
        if quiet_private(c * CHUNK, CHUNK) == super::PrivateSeal::Sealed {
            return true;
        }
        m.quiet.remove(&c);
        self.n.fetch_sub(1, Ordering::AcqRel);
        false
    }

    /// Wakes every quiet chunk `[at, at + len)` meets (`open`: read-write again); how many.
    pub(crate) fn wake(&self, at: u64, len: u64, mut open: impl FnMut(u64, u64) -> bool) -> u64 {
        if self.count() == 0 || len == 0 {
            return 0;
        }
        let mut m = self.map();
        let mut woken = 0;
        for c in at / CHUNK..(at + len).div_ceil(CHUNK) {
            if m.quiet.remove(&c) {
                self.n.fetch_sub(1, Ordering::AcqRel);
                // (A failed open is left as it is: the chunk is out of the set and step 1 asks about it again;
                // a write that then faults finds no quiet chunk and goes on as any other fault.)
                let _ = open(c * CHUNK, CHUNK);
                m.clean.remove(&c);
                woken += 1;
            }
        }
        woken
    }

    /// Whether title address `at` is in a quiet chunk (the fault handler).
    pub(crate) fn holds(&self, at: u64) -> bool {
        self.count() != 0 && self.map().quiet.contains(&(at / CHUNK))
    }

    /// Every quiet chunk now (the safety net).
    pub(crate) fn all(&self) -> Vec<u64> {
        if self.count() == 0 {
            return Vec::new();
        }
        let mut v: Vec<u64> = self.map().quiet.iter().copied().collect();
        v.sort_unstable();
        v
    }

    /// Forgets the clean streaks of chunks `[at, at + len)` meets (the mapping changed under them).
    pub(crate) fn forget(&self, at: u64, len: u64) {
        let mut m = self.map();
        for c in at / CHUNK..(at + len).div_ceil(CHUNK) {
            m.clean.remove(&c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::FakeOs;
    use super::super::{PAGE, RegionKind, Spine, TILE};
    use super::*;

    /// A title write as the platform makes it: one to a quiet chunk faults, and the handler wakes the chunk.
    fn write(s: &Spine, os: &mut FakeOs, at: u64, faults: &mut u64) {
        if os.quiet_ro.contains(&(at / TILE * TILE)) {
            assert_eq!(s.quiet_wake(at, 1, os), 1, "a write to a read-only tile finds its quiet chunk");
            *faults += 1;
        }
        os.write(at, &[7]);
    }

    /// Random title writes over 16 chunks, a few written often and the rest rarely, over 400 harvests: every
    /// page written before a harvest is in its dirty parts, chunks go quiet and wake, and the safety net finds
    /// nothing.
    #[test]
    fn every_write_is_found_with_quiet_chunks() {
        for after in [8, 64] {
            TEST_AFTER.with(|c| c.set(Some(after)));
            every_write_is_found_with_quiet_chunks_in(false);
        }
        TEST_AFTER.with(|c| c.set(None));
    }

    /// The same with gaps in what is bound (6 tiles of every 8): no write-watch call covers a chunk whole, the
    /// pass's looks at a chunk are tallied together (the game's shape: the first form never made a chunk quiet
    /// there).
    #[test]
    fn every_write_is_found_with_quiet_chunks_and_gaps() {
        for after in [8, 64] {
            TEST_AFTER.with(|c| c.set(Some(after)));
            every_write_is_found_with_quiet_chunks_in(true);
        }
        TEST_AFTER.with(|c| c.set(None));
    }

    fn every_write_is_found_with_quiet_chunks_in(gaps: bool) {
        TEST.with(|c| c.set(Some(true)));
        let chunks = 16u64;
        let s = Spine::new(chunks * CHUNK);
        let (mut os, ring, mut mem) = (FakeOs::default(), std::sync::Mutex::new(super::super::Ring::new(32 * TILE)), vec![0u8; 32 * TILE as usize]);
        let base = 0x4000_0000u64;
        s.dir.add(base, chunks * CHUNK, RegionKind::Watched).unwrap();
        if gaps {
            for k in (0..chunks * CHUNK / TILE).step_by(8) {
                s.dir.bind_mark(k, 6);
            }
        } else {
            s.dir.bind_mark(0, chunks * CHUNK / TILE);
        }
        let bound = |at: u64| !gaps || (at - base) / TILE % 8 < 6;
        let missed_before = super::super::QUIET_MISSED.load(Ordering::Relaxed);
        let mut seed = 0x51_u64;
        let mut rnd = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let (mut faults, mut most_quiet) = (0u64, 0usize);
        for epoch in 1..=400u64 {
            let mut written: HashSet<u64> = HashSet::new();
            // Chunks 0-1 at most harvests; the others now and then; chunk 15 only at the start.
            for _ in 0..rnd(6) {
                let c = match rnd(10) {
                    0..=5 => rnd(2),
                    6 if epoch < 20 => 15,
                    _ if rnd(40) == 0 => 2 + rnd(13),
                    _ => continue,
                };
                let at = base + c * CHUNK + rnd(CHUNK / PAGE) * PAGE;
                write(&s, &mut os, at, &mut faults);
                // (A write to a tile nothing binds is nobody's: not harvested.)
                if bound(at) {
                    written.insert(at);
                }
            }
            let p = s.harvest(epoch, &mut os, &ring, &mut mem, || false);
            for &at in &written {
                let t = at / TILE * TILE;
                let bit = 1u16 << ((at % TILE) / PAGE);
                assert!(p.parts.iter().any(|q| q.address == t && q.mask & bit != 0), "harvest {epoch}: the write at {at:#x} is not in its dirty parts");
            }
            most_quiet = most_quiet.max(s.quiet.count());
        }
        assert!(most_quiet >= 10, "the quiet chunks: at most {most_quiet}");
        assert!(faults > 0, "a quiet chunk was written and woken");
        assert_eq!(super::super::QUIET_MISSED.load(Ordering::Relaxed), missed_before, "the safety net found a missed write");
        TEST.with(|c| c.set(None));
    }

    /// A chunk with a store not harvested yet when it is protected stays hot (`Dirty`); one holding a card
    /// tile is not made quiet; a wake opens a quiet chunk read-write.
    #[test]
    fn a_dirty_chunk_or_one_with_a_card_tile_stays_hot() {
        TEST.with(|c| c.set(Some(true)));
        let q = Quiet::default();
        assert!(!q.make(3, |_, _| super::super::PrivateSeal::Dirty));
        assert_eq!(q.count(), 0);
        assert!(q.make(3, |_, _| super::super::PrivateSeal::Sealed));
        assert_eq!(q.pieces(3 * CHUNK - 10, CHUNK + 20), vec![(3 * CHUNK - 10, 10), (4 * CHUNK, 10)]);
        assert!(q.holds(3 * CHUNK + 5));
        let mut opened = Vec::new();
        assert_eq!(
            q.wake(3 * CHUNK + 5, 1, |a, l| {
                opened.push((a, l));
                true
            }),
            1
        );
        assert_eq!(opened, vec![(3 * CHUNK, CHUNK)]);
        assert!(!q.holds(3 * CHUNK + 5));

        let s = Spine::new(2 * CHUNK);
        let (mut os, ring, mut mem) = (FakeOs::default(), std::sync::Mutex::new(super::super::Ring::new(32 * TILE)), vec![0u8; 32 * TILE as usize]);
        let base = 0x4000_0000u64;
        s.dir.add(base, 2 * CHUNK, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 2 * CHUNK / TILE);
        s.card_writes(base + CHUNK + TILE, TILE);
        for epoch in 1..=u64::from(clean_scans()) + 2 {
            s.harvest(epoch, &mut os, &ring, &mut mem, || false);
        }
        assert!(s.quiet.holds(base) && !s.quiet.holds(base + CHUNK), "the chunk with a card tile stays hot");
        s.quiet_wake(base, TILE, &mut os);
        assert!(!s.quiet.holds(base) && !os.quiet_ro.contains(&base), "woken and read-write");
        TEST.with(|c| c.set(None));
    }
}
