//! Upload arenas: memory for `AllocateUploadX` (lists' small uploads the
//! title's shaders reach by address). Translated shaders address 40 bits,
//! so it lives in [4 GiB, 2^37), in write-watched arenas. Each arena is a
//! mirror region of its own, bound once: what the title writes there goes up
//! with the harvest like any title memory, and shaders read it in the mirror.
//!
//! Session 2.8c (the card hang): the arena used to be one 64 MiB ring that
//! wrapped over itself, on the belief that the title never gives upload
//! memory back. It does: `AllocateUploadX` memory belongs to the recording
//! (D3D12: until the list is reset), and a recording runs at every
//! submission until then. A list recorded once and submitted every frame
//! keeps its uploads for good, so the ring wrapped over memory still in use.
//! Now memory is handed out in chunks and given back by its owner
//! ([`crate::list`]'s recording, which the line and the landing hold until
//! the card has finished every batch that sent it). Nothing is reused before
//! that; when no chunk is free a new arena is made.

#[cfg(windows)]
use std::sync::Mutex;

/// What memory is handed out in.
pub(crate) const CHUNK: usize = 16 << 10;
/// An arena's size: the most one allocation can take.
pub(crate) const ARENA: usize = 64 << 20;
/// Arenas at most (4 GiB of upload memory; two threads making one at once
/// may pass it by one): past it allocation fails (the caller counts it), it
/// never reuses memory in use.
const MAX_ARENAS: usize = 64;
const PER_ARENA: usize = ARENA / CHUNK;

/// Which chunks of which arenas are handed out (portable: the native tests
/// run it with made-up bases).
#[derive(Default)]
pub(crate) struct Chunks {
    /// Per arena its base and, per chunk, whether it is handed out.
    arenas: Vec<(usize, Vec<bool>)>,
    used: usize,
}

impl Chunks {
    /// Adds an arena at `base` (`ARENA` bytes).
    pub(crate) fn add(&mut self, base: usize) {
        self.arenas.push((base, vec![false; PER_ARENA]));
    }

    pub(crate) fn arenas(&self) -> usize {
        self.arenas.len()
    }

    pub(crate) fn used(&self) -> usize {
        self.used
    }

    /// `n` free chunks side by side whose start is a multiple of `align`
    /// (a power of two): its address, marked handed out.
    pub(crate) fn take(&mut self, n: usize, align: usize) -> Option<usize> {
        if n == 0 || n > PER_ARENA {
            return None;
        }
        for (base, taken) in &mut self.arenas {
            let mut i = 0;
            while i + n <= PER_ARENA {
                let at = *base + i * CHUNK;
                if !at.is_multiple_of(align) {
                    i += 1;
                    continue;
                }
                match taken[i..i + n].iter().rposition(|&t| t) {
                    Some(last) => i += last + 1,
                    None => {
                        taken[i..i + n].iter_mut().for_each(|t| *t = true);
                        self.used += n;
                        return Some(at);
                    }
                }
            }
        }
        None
    }

    /// The handed-out chunks from the one holding `address` on, as long as
    /// they run (old core `upload::block`): (start, bytes). None if that
    /// chunk is not handed out.
    pub(crate) fn block(&self, address: usize) -> Option<(usize, usize)> {
        let (base, taken) = self.arenas.iter().find(|(b, _)| (*b..*b + ARENA).contains(&address))?;
        let first = (address - base) / CHUNK;
        let n = taken[first..].iter().take_while(|t| **t).count();
        (n > 0).then_some((base + first * CHUNK, n * CHUNK))
    }

    /// Gives back the `n` chunks at `at` from [`Self::take`]. False (and
    /// nothing changed) if they are not all handed out chunks of one arena.
    pub(crate) fn give(&mut self, at: usize, n: usize) -> bool {
        let Some((base, taken)) = self.arenas.iter_mut().find(|(b, _)| (*b..*b + ARENA).contains(&at)) else {
            return false;
        };
        let i = (at - *base) / CHUNK;
        if !(at - *base).is_multiple_of(CHUNK) || i + n > PER_ARENA || !taken[i..i + n].iter().all(|&t| t) {
            return false;
        }
        taken[i..i + n].iter_mut().for_each(|t| *t = false);
        self.used -= n;
        true
    }
}

/// Chunks for `bytes`.
pub(crate) fn chunks_for(bytes: u64) -> usize {
    (bytes as usize).div_ceil(CHUNK)
}

#[cfg(windows)]
static CHUNKS: Mutex<Chunks> = Mutex::new(Chunks { arenas: Vec::new(), used: 0 });

/// Fresh, zeroed, write-watched memory in [4 GiB, 2^37).
#[cfg(windows)]
pub(crate) fn reserve(len: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{
        MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER, MEM_RESERVE, MemExtendedParameterAddressRequirements,
        PAGE_READWRITE, VirtualAlloc2,
    };
    const MEM_WRITE_WATCH: u32 = 0x20_0000;
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: (1usize << 32) as *mut _,
        HighestEndingAddress: ((1usize << 37) - 1) as *mut _,
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: one extended parameter, living through the call.
    let at = unsafe {
        VirtualAlloc2(
            std::ptr::null_mut(),
            std::ptr::null(),
            len,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
            &mut parameter,
            1,
        )
    } as usize;
    (at != 0).then_some(at)
}

/// A new arena (made outside the chunk lock: reserving, the directory and
/// binding are slow): a mirror region, or nothing if the directory refuses
/// it (its memory is released: the card could never see it).
#[cfg(windows)]
fn new_arena() -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    let base = reserve(ARENA)?;
    if let Err(e) = super::spine().dir.add(base as u64, ARENA as u64, super::directory::RegionKind::Watched) {
        tracing::error!(?e, "upload arena: the mirror directory refused it (released)");
        // SAFETY: our own reservation, used by nobody yet.
        unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
        return None;
    }
    // (M3: as the old core, an arena is a title buffer to title memory by
    // address: its pages are closed to stores, and a view into it brings the
    // structures its uploads name. Arenas are never given back.)
    super::address::buffer_made(base, base as u64, ARENA as u64);
    Some(base)
}

/// `bytes` of upload memory at `align` (whole chunks): its address, until
/// [`free`] gives it back.
#[cfg(windows)]
pub(crate) fn allocate(bytes: u64, align: u64) -> Option<u64> {
    let align = (align.max(16).next_power_of_two() as usize).max(CHUNK);
    if bytes == 0 || bytes as usize > ARENA / 4 || align > ARENA / 4 {
        return None;
    }
    let n = chunks_for(bytes);
    let taken = |chunks: &mut Chunks, at: usize| {
        crate::gauges::UPLOAD_CHUNKS.set(chunks.used() as u64);
        crate::gauges::UPLOAD_CHUNKS_PEAK.max(chunks.used() as u64);
        Some(at as u64)
    };
    {
        let mut chunks = CHUNKS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = chunks.take(n, align) {
            return taken(&mut chunks, at);
        }
        if chunks.arenas() >= MAX_ARENAS {
            return None;
        }
    }
    let base = new_arena()?;
    let at = {
        let mut chunks = CHUNKS.lock().unwrap_or_else(|e| e.into_inner());
        chunks.add(base);
        crate::gauges::UPLOAD_ARENAS.set(chunks.arenas() as u64);
        tracing::info!(bytes = ARENA, arenas = chunks.arenas(), "upload arena (lists' uploads, reached by address)");
        let at = chunks.take(n, align)?;
        taken(&mut chunks, at)
    };
    // Bound after it is in the list: a card made meanwhile binds it in
    // `bind_arena` if not here (binding twice binds nothing new).
    if let Some(c) = super::card::card() {
        c.bind_as(base as u64, ARENA as u64, super::asks::Asker::Arena);
    }
    at
}

/// The handed-out upload memory from the chunk holding `address` on
/// ([`Chunks::block`]): (start, bytes).
#[cfg(windows)]
pub(crate) fn block(address: u64) -> Option<(u64, u64)> {
    let chunks = CHUNKS.lock().unwrap_or_else(|e| e.into_inner());
    chunks.block(address as usize).map(|(a, n)| (a as u64, n as u64))
}

/// The card side was made after the arenas: they are bound now.
#[cfg(windows)]
pub(crate) fn bind_arena() {
    let bases: Vec<usize> = CHUNKS.lock().unwrap_or_else(|e| e.into_inner()).arenas.iter().map(|a| a.0).collect();
    if let Some(c) = super::card::card() {
        for base in bases {
            c.bind_as(base as u64, ARENA as u64, super::asks::Asker::Arena);
        }
    }
}

/// Gives back `bytes` at `at` from [`allocate`]. Its owner calls it once the
/// card has finished with it.
#[cfg(windows)]
pub(crate) fn free(at: u64, bytes: u64) {
    let mut chunks = CHUNKS.lock().unwrap_or_else(|e| e.into_inner());
    if !chunks.give(at as usize, chunks_for(bytes)) {
        crate::gauges::UPLOAD_BAD_FREES.add(1);
        tracing::error!(at, bytes, "upload memory given back that was not handed out (ignored)");
        return;
    }
    crate::gauges::UPLOAD_CHUNKS.set(chunks.used() as u64);
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: usize = 1 << 32;

    #[test]
    fn chunks_are_taken_side_by_side_and_given_back() {
        let mut c = Chunks::default();
        assert_eq!(c.take(1, CHUNK), None, "no arena");
        c.add(B);
        let a = c.take(1, CHUNK).unwrap();
        let b = c.take(3, CHUNK).unwrap();
        assert_eq!((a, b), (B, B + CHUNK));
        assert_eq!(c.used(), 4);
        assert!(c.give(a, 1));
        assert!(!c.give(a, 1), "twice");
        assert!(!c.give(b, 4), "more than was taken");
        // A hole of one chunk does not hold two.
        assert_eq!(c.take(2, CHUNK), Some(B + 4 * CHUNK));
        assert_eq!(c.take(1, CHUNK), Some(B), "the hole is reused");
    }

    #[test]
    fn a_block_runs_from_its_chunk_over_the_chunks_handed_out_after_it() {
        // (Old core `upload::block`: what a structure's instances may lie in.)
        let mut c = Chunks::default();
        assert_eq!(c.block(B), None, "no arena");
        c.add(B);
        let a = c.take(2, CHUNK).unwrap();
        let b = c.take(1, CHUNK).unwrap();
        assert_eq!((a, b), (B, B + 2 * CHUNK));
        assert_eq!(c.block(B + 5), Some((B, 3 * CHUNK)), "two allocations side by side run on");
        assert_eq!(c.block(B + CHUNK + 9), Some((B + CHUNK, 2 * CHUNK)), "from the chunk holding the address");
        assert_eq!(c.block(B + 3 * CHUNK), None, "not handed out");
        assert!(c.give(b, 1));
        assert_eq!(c.block(B), Some((B, 2 * CHUNK)));
        assert_eq!(c.block(B + ARENA), None, "past the arena");
    }

    #[test]
    fn nothing_handed_out_is_handed_out_again() {
        let mut c = Chunks::default();
        c.add(B);
        let mut got = Vec::new();
        while let Some(at) = c.take(1, CHUNK) {
            got.push(at);
        }
        assert_eq!(got.len(), PER_ARENA);
        assert_eq!(c.take(1, CHUNK), None, "full: refused, never wrapped");
        c.add(B + ARENA);
        assert_eq!(c.take(1, CHUNK), Some(B + ARENA));
    }

    #[test]
    fn alignment_is_kept() {
        let mut c = Chunks::default();
        c.add(B);
        c.take(1, CHUNK).unwrap();
        let at = c.take(1, 1 << 20).unwrap();
        assert_eq!(at % (1 << 20), 0);
        assert!(at > B);
        assert_eq!(c.take(PER_ARENA + 1, CHUNK), None);
    }
}
