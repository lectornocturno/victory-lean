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
//!
//! shortcut: (a known failure, issue #7; ledger) with the heap bound into
//! the mirror every byte copy of the title is seen, 75-100 k slots a frame
//! in the house, and the sync takes several milliseconds a frame of the
//! harvest gate there: the exit's 1 ms holds for the harness proof's 14 k
//! cases, not for the house (proof `heaps`, case `house`). The PM's.
//!
//! # Pre-rounds
//!
//! shortcut: built and **off by default** (`VICTORY_HEAP_PRE_US`, 0; 1000
//! turns them on; the harness proof turns them on for its two pre-round
//! cases, and off for the cases that time the harvests' syncs alone): in
//! the game house they found nothing to do. For the PM to confirm (ledger).
//!
//! The title writes its records over several milliseconds and then submits.
//! Between harvests, while none is asked for, the harvest worker runs
//! **pre-rounds** when they are on (`memory`'s `pre_round`): the spine's own write watch of
//! the placed heaps' memory, then [`pre`]: the same compare and make as a
//! harvest's, with the API-asked slots taken so far. The harvest's sync
//! ([`sync`]) then has what was written since the last pre-round, and what
//! a pre-round did not get to. What holds, and where it is tested (the
//! spine's half: `memory::harvest::tests::a_pre_rounds_parts_are_the_next_harvests_too`
//! and its neighbours; this half natively in [`model`] below, on the real
//! stack by the harness proof `heaps`, cases `pre_rounds` and `house_pre`):
//!
//! - **(a) Exactness is unchanged.** A slot is made from the record as it is
//!   when the round reads it, and the read comes after the reset of the
//!   page's write watch (the spine resets, then hands the parts over). A
//!   write before the reset is in the page when it is read. A write after
//!   it, a record half written when a pre-round read it included, dirties
//!   the page again: the next pre-round or the harvest compares the record
//!   again and makes it from what it holds then. A pre-round can only make
//!   a slot **earlier** than the harvest would; whatever it made, the last
//!   compare of a record comes after the title's last write to it.
//! - **(b) The harvest is still the last gate.** Every write made before
//!   the title submitted has its page dirty at the gate's harvest, or was
//!   found by an earlier pre-round. What a pre-round found it compared, or
//!   left in the heap's `left` ranges, which the harvest's sync compares
//!   with its own finds; the harvest's sync is never cut. Pre-rounds and
//!   harvests run on **one thread** (the harvest worker), and a round
//!   returns only when all its jobs have (the pool's join; each job fences
//!   its streaming stores): a pre-round's makes are complete before the
//!   harvest behind it begins, so before that harvest is marked done.
//! - **(c) API-asked slots are never lost.** Whichever round comes takes
//!   the heap's `asked` set before it reads any record and makes those
//!   slots from a read under their lock (the compare leaves them out):
//!   asked slots are still read last. The slots of a slot job a pre-round
//!   did not get to (a harvest was asked for) are put back into `asked`,
//!   for the next round. `synced()` moves only with a harvest's sync.
//! - **(d) Texture work stays the harvest's.** Evictions, `retexture`,
//!   textures whose upload is ready, unmirrored retries, stale mirror views
//!   and the retired sweeps are done by the harvest's sync only, after the
//!   texture subscriber of the same harvest, as before. A pre-round also
//!   leaves a heap alone whose slots show textures (texture views on): there
//!   an unchanged record seen in a dirty tile is what tells its texture it
//!   is still wanted, tile by tile, and that stays the harvest's.
//! - **(e) Not on the batch path.** A pre-round's jobs look at `stop` before
//!   they begin (a harvest is asked for) and the round ends with the jobs
//!   under way: grains of at most [`pre_grain`] records. The wait is
//!   measured by the worker and counted in `heap_gate_ms`.
//!
//! Counted apart: the slots a pre-round makes are `heap_pre_slots` on the
//! budget and descriptor lines (their wall `heap_pre_ms`), never
//! `heap_sync_slots`, whose pair `heap_sync_ms` is the harvests' syncs'
//! wall alone (`round::count_made`). [`DONE`]'s slots made (the descriptor
//! line's "by API", "by byte copies") are of every round.
//!
//! In-place rewrites: a pre-round writes host slots earlier than the
//! harvest would have, while the same earlier batches may be on the card.
//! That is the assumption the sync already rests on (the title does not
//! rewrite a record that a batch it has submitted still reads; ledger),
//! over a longer time, not a new one.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use super::heap::{TitleHeap, visible_heaps};
use super::pool::pool;
use super::round::Job;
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

/// What the pre-rounds did, since the start: rounds that had work, slots
/// they made (by API and from bytes: in [`DONE`] too), records they looked
/// at, records they left to a later round (a harvest was asked for), slots
/// by API they put back, rounds with work that a harvest was asked for
/// behind (asked for by the time their jobs had ended: the harvest worker
/// was still in the round).
pub(crate) static PRE: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
pub(crate) const PRE_ROUNDS: usize = 0;
pub(crate) const PRE_MADE: usize = 1;
pub(crate) const PRE_LOOKED: usize = 2;
pub(crate) const PRE_LEFT: usize = 3;
pub(crate) const PRE_PUT_BACK: usize = 4;
pub(crate) const PRE_BEHIND: usize = 5;

/// A pre-round's jobs are under way (the harness proof asks for a harvest
/// at that moment: `harness::pre_working`).
pub(crate) static PRE_WORKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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
static READY: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
static READY_ANY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn textures_ready(ids: &[u64]) {
    READY.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(ids);
    READY_ANY.store(true, Ordering::Release);
}

fn take_ready() -> Vec<u64> {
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

/// The most records a compare job looks at: grains of at most this many
/// records across all the dirty ranges of a heap (`VICTORY_HEAP_GRAIN`), not
/// one job per dirty 64 KiB tile; fewer when the round is small
/// (`round::shape`).
fn grain() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_HEAP_GRAIN").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(2048).clamp(64, 1 << 20))
}

/// The most records a compare job of a **pre-round** looks at
/// (`VICTORY_HEAP_PRE_GRAIN`, default 256): a harvest asked for while a
/// pre-round runs waits for the jobs under way, so they are short (256
/// records: ~25 us of cache hits, ~0.4 ms if every one is a first sight).
fn pre_grain() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_HEAP_PRE_GRAIN").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(256).clamp(16, 1 << 20))
}
/// The most slots a slot job of a pre-round makes.
const PRE_SLOTS: u32 = 64;

/// Jobs of the sync rounds, since the start (the descriptor line).
pub(crate) static JOBS: AtomicU64 = AtomicU64::new(0);

/// What a round is run for.
#[derive(Clone, Copy)]
enum Round<'a> {
    /// A harvest's sync: its dirty `runs`, their dirty `parts`, and of
    /// those the parts only a pre-round found (`seen`).
    Gate { runs: &'a [PageRun], parts: &'a [TileParts], seen: &'a [TileParts] },
    /// A pre-round: the dirty parts the spine just found; `stop`: a harvest
    /// is asked for.
    Pre { parts: &'a [TileParts], stop: &'a (dyn Fn() -> bool + Sync) },
}

/// One sync, for the harvest's dirty `runs` and their dirty `parts`: **one**
/// round of the pool (one wake, or none when there is a single job) over
/// every heap's compare grains and slot lists. `seen`: the parts of `parts`
/// that only a pre-round found since the harvest before (the pre-rounds
/// compared their records, or left them in the heaps' `left` ranges, which
/// this sync takes with its own finds).
pub(crate) fn sync(runs: &[PageRun], parts: &[TileParts], seen: &[TileParts]) {
    round(Round::Gate { runs, parts, seen });
}

/// A pre-round's part of the sync (see the module's text): the compare and
/// make of the records in `parts` and of the API-asked slots so far, in
/// short jobs that look at `stop` before they begin.
pub(crate) fn pre(parts: &[TileParts], stop: &(dyn Fn() -> bool + Sync)) {
    round(Round::Pre { parts, stop });
}

fn round(what: Round<'_>) {
    let started = Instant::now();
    let gate = matches!(what, Round::Gate { .. });
    let device = super::device();
    let raw_constants = victory_shader::emit::raw_constants();
    // (The harvest's sync only: see (d) in the module's text.)
    let retexture = gate && RETEXTURE.swap(false, Ordering::AcqRel);
    let ready = if gate { take_ready() } else { Vec::new() };
    let retry_mirror = gate && crate::memory::card::card().is_some();
    // Read before this sync makes anything: slots found unmirrored are
    // retried only when something became locatable since their last retry
    // (not at every sync: with the mirror room full that was every
    // unmirrored slot, every sync).
    let locatable = crate::memory::locatable_epoch();
    if gate {
        super::heap::sweep_retired();
        super::host::sweep_retired();
    }
    let mut works: Vec<Work> = Vec::new();
    // (Per heap with work: its record ranges to compare; its slot lists, with
    // `force` and whether they are API writes.)
    let mut compares: Vec<(usize, Vec<(u32, u32)>)> = Vec::new();
    let mut slots: Vec<(usize, Vec<u32>, bool, bool)> = Vec::new();
    // (Every dirty tile whole, and the parts the harvest found by itself:
    // each made once, if a heap needs it.)
    let mut whole: Option<Vec<TileParts>> = None;
    let mut fresh: Option<Vec<TileParts>> = None;
    for heap in visible_heaps() {
        let host_now = heap.host.get().and_then(|h| h.as_ref());
        // 0. The records with a byte in a dirty part are **noted first**, in
        // the heap's `left` ranges: whatever this round does not compare (no
        // device or host heap yet, a pre-round cut short or one that leaves
        // the heap alone, a job that panics) stays there for the next round.
        let found = match what {
            Round::Gate { runs, .. } if !runs.iter().any(|r| r.address < heap.end() && r.address + u64::from(r.tiles) * TILE > heap.start) => Vec::new(),
            // While slots show textures (or were nulled by eviction; texture
            // views on) every record of a dirty tile is looked at, as before
            // the parts were used: an unchanged record seen in a dirty tile
            // is what tells its texture it is still wanted
            // (`Book::seen_again`), and that stays as it was.
            Round::Gate { runs, parts, seen } if host_now.is_some_and(|h| h.keeping.len() != 0 || h.evicted.len() != 0) => {
                let found = dirty_in(&heap, whole.get_or_insert_with(|| TileParts::whole(runs)));
                // (The review: the records whole tiles give, and those the dirty parts would.)
                let records = |r: &[(u32, u32)]| r.iter().map(|&(a, b)| u64::from(b - a)).sum::<u64>();
                crate::budget::add(crate::budget::Counter::RvDescWhole, records(&found));
                let by_parts = dirty_in(&heap, fresh.get_or_insert_with(|| super::round::parts_minus(parts, seen)));
                crate::budget::add(crate::budget::Counter::RvDescParts, records(&by_parts));
                found
            }
            // The records to compare: those with a byte in a part the
            // harvest found dirty by itself. The parts only a pre-round
            // found were compared by it, or are in `left`.
            Round::Gate { parts, seen, .. } => dirty_in(&heap, fresh.get_or_insert_with(|| super::round::parts_minus(parts, seen))),
            Round::Pre { parts, .. } => dirty_in(&heap, parts),
        };
        let ranges = {
            let mut left = heap.left.lock().unwrap_or_else(|e| e.into_inner());
            if !found.is_empty() {
                *left = super::round::ranges_union(&left, &found);
            }
            left.clone()
        };
        let Some(device) = device else { continue };
        let asked = match what {
            Round::Pre { stop, .. } => {
                // A pre-round makes no host heap (a harvest's sync does, at
                // its first work), leaves a heap whose slots show textures to
                // the harvest, and takes nothing once a harvest is asked for.
                let Some(host) = host_now else { continue };
                if host.keeping.len() != 0 || host.evicted.len() != 0 || (ranges.is_empty() && heap.asked.len() == 0) || stop() {
                    continue;
                }
                let asked = heap.asked.take();
                let work = works.len();
                slots.push((work, asked.clone(), false, true));
                asked
            }
            Round::Gate { .. } => {
                // Nothing to do for this heap: no API writes, no record to
                // compare, nothing waiting (the common case: a sync runs at
                // every harvest).
                let ready_slots = if ready.is_empty() { Vec::new() } else { host_now.map_or_else(Vec::new, |h| h.take_waiting(&ready)) };
                // The unmirrored slots to retry: those of before this sync (what it
                // finds unmirrored itself was looked up after the epoch was read).
                let unmirrored = match host_now {
                    Some(h) if retry_mirror && h.unmirrored.len() > 0 && h.retry_unmirrored(locatable) => h.unmirrored.all(),
                    _ => Vec::new(),
                };
                // Slots that show a view of a mirror place, when a region
                // left the directory since the last sync: made again
                // whatever their key (`Book::stale_mirror`).
                let stale = host_now.map_or_else(Vec::new, |h| h.stale_mirror());
                let waiting = !ready_slots.is_empty()
                    || !unmirrored.is_empty()
                    || !stale.is_empty()
                    || host_now.is_some_and(|h| h.redo.len() > 0 || (retexture && h.textures.len() > 0));
                if heap.asked.len() == 0 && !waiting && heap.host.get().is_some() && ranges.is_empty() {
                    continue;
                }
                // (Taken before any record of this round is read: an API write that
                // comes later is the next round's.)
                let asked = heap.asked.take();
                // The host heap is made here, on the harvest worker, at the first
                // sync that has work for it.
                let host = heap.host.get_or_init(|| super::host::HostHeap::new(device, heap.samplers(), heap.desc.count));
                let Some(host) = host.as_ref() else {
                    // No host heap can be made: nothing shows this heap's
                    // slots, and its records are not kept for later.
                    heap.left.lock().unwrap_or_else(|e| e.into_inner()).clear();
                    continue;
                };
                let work = works.len();
                // 2. Slots written by API (read last, under their locks).
                slots.push((work, asked.clone(), false, true));
                // 3. Slots that could not be made before and now may be, and
                // slots an earlier round was to make and did not.
                let mut again = ready_slots;
                again.extend(unmirrored);
                again.extend(stale);
                again.extend(host.redo.take());
                if retexture && host.textures.len() > 0 {
                    again.extend(host.textures.all());
                }
                slots.push((work, again, true, false));
                asked
            }
        };
        let work = works.len();
        // 1. Records copied as bytes: the ranges, cut into grains below.
        let per_tile = (TILE / u64::from(heap.step.max(1))) as u32;
        DONE[RANGES].fetch_add(ranges.iter().map(|&(a, b)| u64::from((b - a).div_ceil(per_tile))).sum(), Ordering::Relaxed);
        compares.push((work, ranges));
        works.push(Work { heap, asked });
    }
    let Some(device) = device else { return };
    if works.is_empty() {
        if gate {
            ended(started);
        }
        return;
    }
    // The round's shape, from all its work: a small sync is made here, on
    // the harvest worker alone (waking the helpers costs more than it
    // saves); a large one is cut so that every thread of the pool has
    // several jobs to take, whatever each turns out to cost. A pre-round's
    // jobs are short whatever its size: a harvest asked for meanwhile waits
    // for the ones under way.
    let records: u64 = compares.iter().flat_map(|(_, r)| r.iter()).map(|&(a, b)| u64::from(b - a)).sum();
    let writes: u64 = slots.iter().map(|(_, s, ..)| s.len() as u64).sum();
    let mut shape = super::round::shape(records, writes, pool().threads(), if gate { grain() } else { grain().min(pre_grain()) });
    if !gate {
        shape.slots = shape.slots.min(PRE_SLOTS);
    }
    let jobs = super::round::jobs(compares, slots, shape);
    // Which jobs were done to their end (a job a pre-round did not begin,
    // or one that panicked, is not: what it held is kept below).
    let done: Vec<std::sync::atomic::AtomicBool> = jobs.iter().map(|_| std::sync::atomic::AtomicBool::new(false)).collect();
    let stop: Option<&(dyn Fn() -> bool + Sync)> = match what {
        Round::Pre { stop, .. } => Some(stop),
        Round::Gate { .. } => None,
    };
    let (looked, made_bytes, made_api, retried) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    JOBS.fetch_add(jobs.len() as u64, Ordering::Relaxed);
    if !gate {
        PRE_WORKING.store(true, Ordering::Release);
    }
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pool().run_on(if shape.inline { 1 } else { usize::MAX }, jobs.len(), &|n| {
            // A harvest is asked for: the pre-round's jobs not begun are left.
            if stop.is_some_and(|stop| stop()) {
                return;
            }
            // The makes' stores into the host heap are streaming stores: out of
            // this core's buffers before the job is counted done, so before the
            // pool lets its caller (the harvest worker) go on. (A drop guard: a
            // job that panics has fenced what it stored, too.)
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
                    // The core's own remakes (slots moved to a small copy, a
                    // texture uploaded or grown, retried): they never grow a
                    // copy (T3, `texture::policy::grows`).
                    let _forced = crate::texture::forced(*force && !*api);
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
            done[n].store(true, Ordering::Release);
        });
    }));
    // (Whether a harvest was asked for by the time the pre-round's jobs
    // had ended: it came behind a pre-round with work.)
    let behind = stop.is_some_and(|stop| stop());
    if !gate {
        PRE_WORKING.store(false, Ordering::Release);
    }
    // What the round did not get done is kept: the compared records leave
    // the heaps' `left` ranges, the rest stay for the next round; slots by
    // API go back into `asked` (the next round takes them), slots that were
    // to be made whatever their key into `redo` (the next harvest's sync).
    let undone = super::round::undone(works.len(), &jobs, &done);
    for (w, kept) in works.iter().zip(undone.works) {
        let heap = &w.heap;
        if !kept.compared.is_empty() {
            let mut left = heap.left.lock().unwrap_or_else(|e| e.into_inner());
            *left = super::round::ranges_minus(&left, kept.compared);
        }
        for index in kept.asked {
            heap.asked.put(index);
        }
        if let Some(host) = heap.host.get().and_then(|h| h.as_ref()) {
            for index in kept.redo {
                host.redo.put(index);
            }
        }
    }
    let (left_records, put_back) = (undone.left_records, undone.put_back);
    let (looked, made_bytes, made_api, retried) = (looked.into_inner(), made_bytes.into_inner(), made_api.into_inner(), retried.into_inner());
    DONE[LOOKED].fetch_add(looked, Ordering::Relaxed);
    DONE[BY_BYTES].fetch_add(made_bytes, Ordering::Relaxed);
    DONE[BY_API].fetch_add(made_api, Ordering::Relaxed);
    DONE[RETRIED].fetch_add(retried, Ordering::Relaxed);
    // On the budget line a harvest's sync and a pre-round count their slots
    // apart, each beside its own wall (`heap_sync_slots` / `heap_sync_ms`,
    // `heap_pre_slots` / `heap_pre_ms`).
    super::round::count_made(gate, made_bytes + made_api + retried);
    if gate {
        ended(started);
    } else {
        PRE[PRE_BEHIND].fetch_add(u64::from(behind), Ordering::Relaxed);
        PRE[PRE_ROUNDS].fetch_add(1, Ordering::Relaxed);
        PRE[PRE_MADE].fetch_add(made_bytes + made_api, Ordering::Relaxed);
        PRE[PRE_LOOKED].fetch_add(looked, Ordering::Relaxed);
        PRE[PRE_LEFT].fetch_add(left_records, Ordering::Relaxed);
        PRE[PRE_PUT_BACK].fetch_add(put_back, Ordering::Relaxed);
    }
    // A job panicked (the pool raised it again once every job had ended):
    // what it held is kept above, and the panic is the caller's (the diff
    // worker says it; the harvest worker goes on).
    if let Err(e) = ran {
        std::panic::resume_unwind(e);
    }
}

/// A harvest's sync ended: its wall (the syncs' own, the pair of
/// `heap_sync_slots`; a pre-round's is the harvest worker's to count,
/// `memory`'s `pre_round_on`: `heap_pre_ms`).
fn ended(started: Instant) {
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
            let read = t.elapsed().as_nanos() as u64;
            crate::budget::add(crate::budget::Counter::RvDescReadNs, read);
            let touches = host.compare(maker.writes(), &bytes[..len], step as usize, first as u32, asked, &mut changed);
            crate::budget::add(crate::budget::Counter::RvDescTouches, touches);
            crate::budget::add(crate::budget::Counter::RvDescCmpNs, (t.elapsed().as_nanos() as u64).saturating_sub(read));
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
