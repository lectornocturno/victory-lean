//! The diff worker: brings the host heaps up to the title's records, once
//! per harvest, on the harvest worker and a few helpers of its own, never on
//! the submit thread. A batch is sent only after its harvest and every
//! subscriber's part of it are done (the line's last gate), so the slots a
//! batch reads are in place before it goes.
//!
//! Two sources of changed slots, both taken here:
//! 1. **API writes** (`Create*View`, `CopyDescriptors*`): the methods mark
//!    the slot in the heap's `asked` set. Every write made before the title
//!    submitted a batch is marked before that batch's harvest is asked for
//!    (the line asks once the batch's other gates are met), so this harvest
//!    takes it.
//! 2. **Records the title copies as bytes** with its own code: the heap's
//!    dirty tiles come with the harvest (the heap is bound into the mirror
//!    or tracked, so the spine watches it), each with its dirty 4 KiB parts
//!    (`memory::TileParts`); each whole record with a byte in a dirty part
//!    whose key (`record::key_of`) differs from the one its host slot was
//!    made from is made again. A record no dirty part touches was not
//!    written since the harvest before, and is not looked at.
//!
//! A record copied as bytes is read **once**: the read of its dirty range,
//! taken after the harvest's reset, serves the compare and the make
//! (`HostHeap::make_key`), so a write after it dirtied the page again and is
//! the next harvest's. Ranges are cut by record index, so each record has
//! one owner. API-asked and retried slots are read under their slot's lock
//! (`HostHeap::make`), after the byte compare: a record the title wrote by
//! API while the compare read the page is made from its new bytes last.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use super::heap::{TitleHeap, visible_heaps};
use super::pool::pool;
use crate::memory::{PageRun, TILE, TileParts};

/// What a sync did (since the start; the descriptor line takes differences).
pub(crate) static DONE: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
/// [`DONE`]: syncs, slots made from API writes, slots made from byte copies,
/// slots looked at in dirty tiles, slots retried (unmirrored, textures),
/// nanoseconds.
pub(crate) const SYNCS: usize = 0;
pub(crate) const BY_API: usize = 1;
pub(crate) const BY_BYTES: usize = 2;
pub(crate) const LOOKED: usize = 3;
pub(crate) const RETRIED: usize = 4;
pub(crate) const NANOS: usize = 5;
/// Dirty ranges of heaps compared (runs of dirty parts, each counted as the
/// 64 KiB tiles' worth of records it holds, 1 at least); thread nanoseconds comparing and
/// making records copied as bytes; nanoseconds making the rest (API, retried).
pub(crate) const RANGES: usize = 6;
pub(crate) const COMPARE_NS: usize = 7;
pub(crate) const MAKE_NS: usize = 8;

/// The walls of the last second's syncs (the descriptor line's p50 and p90).
static WALLS: std::sync::Mutex<super::round::Walls> = std::sync::Mutex::new(super::round::Walls::new());

/// (p50, p90, how many) of the walls of the syncs of the last second, nanoseconds.
pub(crate) fn walls() -> (u64, u64, usize) {
    WALLS.lock().unwrap_or_else(|e| e.into_inner()).percentiles(crate::line::now_ns())
}

/// Asks for every texture slot to be made again at the next sync (2.5, when
/// host textures come or change).
static RETEXTURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Serials of filled textures whose first upload is recorded (or given up):
/// the slots that waited for them are made at the next sync.
static READY: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
static READY_ANY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn textures_ready(serials: &[u32]) {
    READY.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(serials);
    READY_ANY.store(true, Ordering::Release);
}

fn take_ready() -> Vec<u32> {
    if !READY_ANY.swap(false, Ordering::AcqRel) {
        return Vec::new();
    }
    std::mem::take(&mut *READY.lock().unwrap_or_else(|e| e.into_inner()))
}

pub(crate) fn retexture() {
    RETEXTURE.store(true, Ordering::Release);
}

/// One heap's part of a sync.
struct Work {
    heap: std::sync::Arc<TitleHeap>,
    /// Slots written by API, in order (the byte compare leaves them to the
    /// slot jobs, which read them last).
    asked: Vec<u32>,
}

/// One job of a sync's round. Any thread of the pool takes any job: no two
/// jobs make one slot from different reads of one kind (records are cut by
/// index, so each has one compare job; slots asked by API are left out of
/// the compare), and a slot job reads its record under the slot's lock.
enum Job {
    /// Compare the records of these index ranges of `work`'s heap with the
    /// keys their host slots were made from, and make those that differ.
    Compare { work: usize, pieces: Vec<(u32, u32)> },
    /// Make these slots of `work`'s heap, each read under its lock
    /// (`force`: whatever its key).
    Slots { work: usize, slots: Vec<u32>, force: bool, api: bool },
}

/// The most records a compare job looks at: grains of at most this many
/// records across all the dirty ranges of a heap (`VICTORY_HEAP_GRAIN`), not
/// one job per dirty 64 KiB tile; fewer when the round is small
/// (`round::shape`).
fn grain() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_HEAP_GRAIN").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(2048).clamp(64, 1 << 20))
}

/// Jobs of the sync rounds, since the start (the descriptor line).
pub(crate) static JOBS: AtomicU64 = AtomicU64::new(0);

/// One sync, for the harvest's dirty `runs` and their dirty `parts`: **one**
/// round of the pool (one wake, or none when there is a single job) over
/// every heap's compare grains and slot lists.
pub(crate) fn sync(runs: &[PageRun], parts: &[TileParts]) {
    let started = Instant::now();
    let Some(device) = super::device() else { return };
    let raw_constants = victory_shader::emit::raw_constants();
    let retexture = RETEXTURE.swap(false, Ordering::AcqRel);
    let ready = take_ready();
    let retry_mirror = crate::memory::card::card().is_some();
    // Read before this sync makes anything: slots found unmirrored are
    // retried only when something became locatable since their last retry
    // (not at every sync: with the mirror room full that was every
    // unmirrored slot, every sync).
    let locatable = crate::memory::locatable_epoch();
    super::heap::sweep_retired();
    super::host::sweep_retired();
    let mut works: Vec<Work> = Vec::new();
    // (Per heap with work: its dirty record ranges; its slot lists, with
    // `force` and whether they are API writes.)
    let mut compares: Vec<(usize, Vec<(u32, u32)>)> = Vec::new();
    let mut slots: Vec<(usize, Vec<u32>, bool, bool)> = Vec::new();
    // (Every dirty tile whole: made once, if a heap needs it.)
    let mut whole: Option<Vec<TileParts>> = None;
    for heap in visible_heaps() {
        // Nothing to do for this heap: no API writes, no dirty tile of it,
        // nothing waiting (the common case: a sync runs at every harvest).
        let ready_slots = if ready.is_empty() { Vec::new() } else { heap.host.get().and_then(|h| h.as_ref()).map_or_else(Vec::new, |h| h.take_waiting(&ready)) };
        // The unmirrored slots to retry: those of before this sync (what it
        // finds unmirrored itself was looked up after the epoch was read).
        let unmirrored = match heap.host.get().and_then(|h| h.as_ref()) {
            Some(h) if retry_mirror && h.unmirrored.len() > 0 && h.retry_unmirrored(locatable) => h.unmirrored.all(),
            _ => Vec::new(),
        };
        let waiting = !ready_slots.is_empty()
            || !unmirrored.is_empty()
            || heap.host.get().and_then(|h| h.as_ref()).is_some_and(|h| retexture && h.textures.len() > 0);
        if heap.asked.len() == 0 && !waiting && heap.host.get().is_some() && !runs.iter().any(|r| r.address < heap.end() && r.address + u64::from(r.tiles) * TILE > heap.start) {
            continue;
        }
        // (Taken before any record of this round is read: an API write that
        // comes later is the next round's.)
        let asked = heap.asked.take();
        // The host heap is made here, on the harvest worker, at the first
        // sync that has work for it.
        let host = heap.host.get_or_init(|| super::host::HostHeap::new(device, heap.samplers(), heap.desc.count));
        let Some(host) = host.as_ref() else { continue };
        // The records to compare: those with a byte in a dirty part. While
        // slots show textures (or were nulled by eviction; texture views on)
        // every record of a dirty tile is looked at, as before the parts
        // were used: an unchanged record seen in a dirty tile is what tells
        // its texture it is still wanted (`Book::seen_again`), and that
        // stays as it was.
        let ranges = if host.keeping.len() != 0 || host.evicted.len() != 0 {
            dirty_in(&heap, whole.get_or_insert_with(|| TileParts::whole(runs)))
        } else {
            dirty_in(&heap, parts)
        };
        let work = works.len();
        // 1. Records copied as bytes: the dirty ranges, cut into grains below.
        let per_tile = (TILE / u64::from(heap.step.max(1))) as u32;
        DONE[RANGES].fetch_add(ranges.iter().map(|&(a, b)| u64::from((b - a).div_ceil(per_tile))).sum(), Ordering::Relaxed);
        compares.push((work, ranges));
        // 2. Slots written by API (read last, under their locks).
        slots.push((work, asked.clone(), false, true));
        // 3. Slots that could not be made before and now may be.
        let mut again = ready_slots;
        again.extend(unmirrored);
        if retexture && host.textures.len() > 0 {
            again.extend(host.textures.all());
        }
        slots.push((work, again, true, false));
        works.push(Work { heap, asked });
    }
    // The round's shape, from all its work: a small sync is made here, on
    // the harvest worker alone (waking the helpers costs more than it
    // saves); a large one is cut so that every thread of the pool has
    // several jobs to take, whatever each turns out to cost.
    let records: u64 = compares.iter().flat_map(|(_, r)| r.iter()).map(|&(a, b)| u64::from(b - a)).sum();
    let writes: u64 = slots.iter().map(|(_, s, ..)| s.len() as u64).sum();
    let shape = super::round::shape(records, writes, pool().threads(), grain());
    let mut jobs: Vec<Job> = Vec::new();
    for (work, ranges) in compares {
        jobs.extend(super::round::grains(&ranges, shape.grain).into_iter().map(|pieces| Job::Compare { work, pieces }));
    }
    for (work, list, force, api) in slots {
        jobs.extend(list.chunks(shape.slots.max(1) as usize).map(|c| Job::Slots { work, slots: c.to_vec(), force, api }));
    }
    let (looked, made_bytes, made_api, retried) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    JOBS.fetch_add(jobs.len() as u64, Ordering::Relaxed);
    pool().run_on(if shape.inline { 1 } else { usize::MAX }, jobs.len(), &|n| {
        // The makes' stores into the host heap are streaming stores: out of
        // this core's buffers before the job is counted done, so before the
        // pool lets its caller (the harvest) go on. (A drop guard: a job
        // that panics has fenced what it stored, too.)
        let _fence = Fence;
        let t = Instant::now();
        match &jobs[n] {
            Job::Compare { work, pieces } => {
                let w = &works[*work];
                let Some(host) = w.heap.host.get().and_then(|h| h.as_ref()) else { return };
                let (seen, made, compare_ns) = compare_and_make(&mut host.maker(device, raw_constants), &w.heap, host, pieces, &w.asked);
                looked.fetch_add(seen, Ordering::Relaxed);
                made_bytes.fetch_add(made, Ordering::Relaxed);
                DONE[COMPARE_NS].fetch_add(compare_ns, Ordering::Relaxed);
                DONE[MAKE_NS].fetch_add((t.elapsed().as_nanos() as u64).saturating_sub(compare_ns), Ordering::Relaxed);
            }
            Job::Slots { work, slots, force, api } => {
                let w = &works[*work];
                let Some(host) = w.heap.host.get().and_then(|h| h.as_ref()) else { return };
                let mut k = 0;
                let mut maker = host.maker(device, raw_constants);
                for &index in slots {
                    k += u64::from(maker.make(index, w.heap.handle(index), *force));
                }
                drop(maker);
                if *api { &made_api } else { &retried }.fetch_add(k, Ordering::Relaxed);
                DONE[MAKE_NS].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }
    });
    let (looked, made_bytes, made_api, retried) = (looked.into_inner(), made_bytes.into_inner(), made_api.into_inner(), retried.into_inner());
    DONE[LOOKED].fetch_add(looked, Ordering::Relaxed);
    DONE[BY_BYTES].fetch_add(made_bytes, Ordering::Relaxed);
    DONE[BY_API].fetch_add(made_api, Ordering::Relaxed);
    DONE[RETRIED].fetch_add(retried, Ordering::Relaxed);
    crate::budget::add(crate::budget::Counter::HeapSyncSlots, made_bytes + made_api + retried);
    let nanos = started.elapsed().as_nanos() as u64;
    WALLS.lock().unwrap_or_else(|e| e.into_inner()).push(crate::line::now_ns(), nanos);
    DONE[SYNCS].fetch_add(1, Ordering::Relaxed);
    DONE[NANOS].fetch_add(nanos, Ordering::Relaxed);
    crate::budget::add(crate::budget::Counter::HeapSyncNs, nanos);
}

/// The records of `heap` with a byte in a dirty part of the dirty tiles, as
/// record index ranges cut by record index (`round::record_ranges`: a record
/// across a part or tile boundary has one owner).
fn dirty_in(heap: &TitleHeap, parts: &[TileParts]) -> Vec<(u32, u32)> {
    if !heap.placed {
        return Vec::new();
    }
    super::round::record_ranges(heap.start, u64::from(heap.step), heap.desc.count, parts)
}

std::thread_local! {
    /// A sync thread's copy of the records it compares (not zeroed again).
    static SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Compares the records of `pieces` (record index ranges, each read once)
/// with the keys their host slots were made from and makes those that differ
/// (but slots in `asked`, sorted). (Records looked at, slots made, thread
/// nanoseconds of the reads and compares.)
fn compare_and_make(maker: &mut super::host::Maker<'_>, heap: &TitleHeap, host: &super::host::HostHeap, pieces: &[(u32, u32)], asked: &[u32]) -> (u64, u64, u64) {
    let step = u64::from(heap.step);
    let (mut looked, mut made, mut compare_ns) = (0, 0, 0);
    // (Slot, the key read from its record.)
    let mut changed: Vec<(u32, u64)> = Vec::new();
    for &(a, b) in pieces {
        // (The cheap clock: a grain is up to sixteen pieces now, one a run of dirty parts.)
        let t = crate::clock::Instant::now();
        // Whole records, each in one piece only (title slots past the host
        // heap's cap have no host slot).
        let (first, end) = (u64::from(a), u64::from(b.min(host.count)));
        if first >= end {
            continue;
        }
        changed.clear();
        SCRATCH.with(|scratch| {
            let mut bytes = scratch.borrow_mut();
            let len = ((end - first) * step) as usize;
            if bytes.len() < len {
                bytes.resize(len, 0);
            }
            crate::memory::read_title(heap.start + first * step, &mut bytes[..len]);
            host.compare(maker.writes(), &bytes[..len], step as usize, first as u32, asked, &mut changed);
        });
        compare_ns += t.elapsed().as_nanos() as u64;
        // Made from the key just read: this one read of the piece (taken
        // after the harvest's reset) serves the compare and the make.
        for &(index, key) in &changed {
            made += u64::from(maker.make_key(index, key));
        }
        looked += end - first;
    }
    (looked, made, compare_ns)
}

/// Ends a job's streaming stores: vkd3d-proton copies a descriptor into a
/// shader-visible heap with non-temporal stores and no barrier after them
/// (`vkd3d_private.h` `d3d12_desc_copy_embedded_resource_single_32`, the
/// `heap_32_32_planar` path: two `_mm_stream_si128`; it fences only when a
/// list is closed or executed), so the last stores of a job could still sit
/// in its core's write-combining buffers when the harvest is called done.
/// Each thread that made slots fences before its job returns, so before the
/// pool's caller is released. (The locked operations that followed every
/// make before did this by accident.)
/// [`flush_stores`] when it drops (a job's end, a panic's unwind too).
struct Fence;

impl Drop for Fence {
    fn drop(&mut self) {
        flush_stores();
    }
}

#[inline]
pub(crate) fn flush_stores() {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: a store fence; no memory is touched (SSE is always there on x86-64).
    unsafe {
        core::arch::x86_64::_mm_sfence()
    };
}
