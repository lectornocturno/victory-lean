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
//!    dirty tiles come with the harvest (the heap is bound into the mirror,
//!    so the spine watches it); each whole record in them whose key
//!    (`record::key_of`) differs from the one its host slot was made from is
//!    made again.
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
use crate::memory::{PageRun, TILE};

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
/// Dirty 64 KiB ranges of heaps compared; thread nanoseconds comparing and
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

/// Slots made per job of the pool.
const PER_JOB: usize = 512;
/// Bytes of dirty heap compared per job.
const COMPARE_BYTES: u64 = TILE;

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

/// One sync, for the harvest's dirty `runs`.
pub(crate) fn sync(runs: &[PageRun]) {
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
        let byte_ranges = dirty_in(&heap, runs);
        let asked = heap.asked.take();
        let host = heap.host.get_or_init(|| super::host::HostHeap::new(device, heap.samplers(), heap.desc.count));
        let Some(host) = host.as_ref() else { continue };
        // 1. Records copied as bytes: compare keys in the dirty tiles and make
        // what changed, in one pass of the pool (slots asked by API are left
        // to step 2, which reads them last).
        DONE[RANGES].fetch_add(byte_ranges.len() as u64, Ordering::Relaxed);
        let made_bytes = compare_and_make(device, &heap, host, &byte_ranges, &asked, raw_constants);
        let t = Instant::now();
        // 2. Slots written by API, after (see the module header).
        let made_api = make_all(device, &heap, host, &asked, false, raw_constants);
        // 3. Slots that could not be made before and now may be.
        let mut again = ready_slots;
        again.extend(unmirrored);
        if retexture && host.textures.len() > 0 {
            again.extend(host.textures.all());
        }
        let retried = make_all(device, &heap, host, &again, true, raw_constants);
        DONE[MAKE_NS].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        DONE[BY_BYTES].fetch_add(made_bytes, Ordering::Relaxed);
        DONE[BY_API].fetch_add(made_api, Ordering::Relaxed);
        DONE[RETRIED].fetch_add(retried, Ordering::Relaxed);
        crate::budget::add(crate::budget::Counter::HeapSyncSlots, made_bytes + made_api + retried);
    }
    let nanos = started.elapsed().as_nanos() as u64;
    WALLS.lock().unwrap_or_else(|e| e.into_inner()).push(crate::line::now_ns(), nanos);
    DONE[SYNCS].fetch_add(1, Ordering::Relaxed);
    DONE[NANOS].fetch_add(nanos, Ordering::Relaxed);
    crate::budget::add(crate::budget::Counter::HeapSyncNs, nanos);
}

/// The records of `heap` with a byte in the dirty `runs`, as record index
/// ranges cut by record index (`round::record_ranges`: a record across a
/// tile boundary has one owner), in pieces of one job each.
fn dirty_in(heap: &TitleHeap, runs: &[PageRun]) -> Vec<(u32, u32)> {
    if !heap.placed {
        return Vec::new();
    }
    let step = u64::from(heap.step);
    super::round::pieces(&super::round::record_ranges(heap.start, step, heap.desc.count, runs), (COMPARE_BYTES / step) as u32)
}

std::thread_local! {
    /// A sync thread's copy of the records it compares (not zeroed again).
    static SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Compares the records in `ranges` with the keys their host slots were made
/// from and makes those that differ (but slots in `asked`, sorted). How many
/// were made. Thread time of the comparing and making goes to [`DONE`].
fn compare_and_make(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    heap: &TitleHeap,
    host: &super::host::HostHeap,
    ranges: &[(u32, u32)],
    asked: &[u32],
    raw_constants: bool,
) -> u64 {
    if ranges.is_empty() {
        return 0;
    }
    let step = u64::from(heap.step);
    let (looked, made) = (AtomicU64::new(0), AtomicU64::new(0));
    pool().run(ranges.len(), &|n| {
        let t = Instant::now();
        // Whole records, each in one range only (title slots past the host
        // heap's cap have no host slot).
        let (first, end) = (u64::from(ranges[n].0), u64::from(ranges[n].1.min(host.count)));
        if first >= end {
            return;
        }
        // (Slot, the key read from its record.)
        let mut changed: Vec<(u32, u64)> = Vec::new();
        SCRATCH.with(|scratch| {
            let mut bytes = scratch.borrow_mut();
            let len = ((end - first) * step) as usize;
            if bytes.len() < len {
                bytes.resize(len, 0);
            }
            crate::memory::read_title(heap.start + first * step, &mut bytes[..len]);
            for (k, record) in bytes[..len].chunks_exact(step as usize).enumerate() {
                let w = |i: usize| u32::from_le_bytes(record[4 * i..4 * i + 4].try_into().unwrap_or_default());
                let index = (first + k as u64) as u32;
                if asked.binary_search(&index).is_ok() {
                    continue;
                }
                // A record whose key is unchanged is seen again: its texture
                // is still wanted, and a slot nulled by eviction is remade.
                let key = super::record::key_of([w(0), w(1), w(2)]);
                if key != host.made_key(index) || host.seen_again(index) {
                    changed.push((index, key));
                }
            }
        });
        let compared = Instant::now();
        let mut k = 0;
        // Made from the key just read: this one read of the range (taken
        // after the harvest's reset) serves the compare and the make.
        for (index, key) in changed {
            k += u64::from(host.make_key(device, index, key, raw_constants));
        }
        // The makes' stores into the host heap are streaming stores
        // (vkd3d-proton's descriptor copy): out of this core's buffers
        // before the job is counted done.
        flush_stores();
        looked.fetch_add(end - first, Ordering::Relaxed);
        made.fetch_add(k, Ordering::Relaxed);
        DONE[COMPARE_NS].fetch_add((compared - t).as_nanos() as u64, Ordering::Relaxed);
        DONE[MAKE_NS].fetch_add(compared.elapsed().as_nanos() as u64, Ordering::Relaxed);
    });
    DONE[LOOKED].fetch_add(looked.into_inner(), Ordering::Relaxed);
    made.into_inner()
}

/// Ends a job's streaming stores: vkd3d-proton copies a descriptor into a
/// shader-visible heap with non-temporal stores and no barrier after them
/// (it fences only when a list is closed or executed), so the last stores of
/// a job could still sit in its core's write-combining buffers when the
/// harvest is called done. Each thread that made slots fences before its job
/// returns, so before the pool's caller is released. (The locked operations
/// that followed every make before did this by accident.)
#[inline]
pub(crate) fn flush_stores() {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: a store fence; no memory is touched (SSE is always there on x86-64).
    unsafe {
        core::arch::x86_64::_mm_sfence()
    };
}

/// Makes `slots` (each read again under its lock); how many were made.
fn make_all(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    heap: &TitleHeap,
    host: &super::host::HostHeap,
    slots: &[u32],
    force: bool,
    raw_constants: bool,
) -> u64 {
    let made = AtomicU64::new(0);
    pool().run(slots.len().div_ceil(PER_JOB), &|n| {
        let mut k = 0;
        for &index in &slots[n * PER_JOB..((n + 1) * PER_JOB).min(slots.len())] {
            k += u64::from(host.make(device, index, heap.handle(index), force, raw_constants));
        }
        flush_stores();
        made.fetch_add(k, Ordering::Relaxed);
    });
    made.into_inner()
}

