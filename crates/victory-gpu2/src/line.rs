//! The submission line (session 2.3, "line, landing, present"): queues,
//! fences, `ExecuteCommandLists(X)`, the line with its gates, value waits
//! and list cuts, the landing thread, `PresentX`, compose and frame pacing.
//! **Owns** the queue and fence tables ([`QUEUE`], [`NEWER_QUEUE`],
//! [`FENCE`]) and the device slots of [`fill_device`].
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Line" and "Landing"):
//! - The title's queues onto **one** host queue ([`order`]), in an order that
//!   respects every title queue's own order and the gates between them.
//! - The submit thread does **only** order, gates, stitch, send. It checks
//!   gates; it never does their work. Its worked time is
//!   `budget::Counter::SubmitNs` (budget ≤ 5 ms a frame); nothing else runs
//!   on it (`budget::Counter::SubmitOtherNs` stays 0).
//! - An entry's [`Gate`]s are met in [`Gate::rank`] order. Once its other
//!   gates are met, the line *requests* the harvest
//!   (`memory::request_harvest`, returns at once; workers do it) and the
//!   entry waits on [`Gate::Harvest`], **last**: a released list must not
//!   read memory the title wrote in response to a value or fence. The
//!   harvest includes the heap's dirty-page sync and the texture uploads
//!   (`memory::DirtySubscriber`), so they are behind the same gate.
//!   [`Gate::HeapSynced`] covers only slots written by API calls.
//! - **Met by order.** A fence or value gate is also met when work already
//!   sent to the host queue will set that fence or store that value when it
//!   lands: everything sent later runs after it on the one host queue. So a
//!   queue waiting for another queue's signal is sent right behind it, and
//!   the line never waits for the card inside a frame
//!   (`budget::Counter::SyncPoints`, an invariant: 0).
//! - What goes to the host queue, in order: the harvest's card work, the
//!   stitch, the lists' pieces, the readback copies, then one host fence
//!   signal for what was sent together.
//! - Landing ([`landing`]), after the host fence, in order: the readback list
//!   entries ([`Landing::Readback`]), bottom-of-pipe values, timestamps and
//!   query results as CPU stores, fence sets. Nothing else. (The plan said
//!   query results do not exist on this title; they do: the census counts
//!   36 queries and 4 resolves in two frames, and the old core writes them.)
//! - A queue's signal with nothing of that queue on the card lands at once
//!   (by the queue's own last host value), not behind other queues' work.
//! - Title waits on fences count, beyond card completion, into
//!   `budget::Counter::TitleWaitNs` (budget ≤ 3 ms a frame): see [`fence`].
//!
//! The resubmitted list: one list is submitted every frame, alone and first
//! on its queue, without ever being recorded again (census in the digest,
//! session 2.0). A submission runs what the list holds, every time
//! (`list::submitted`); the old core ran it empty from its second
//! submission on (`list.rs` `detach`).
//!
//! 2.3 sent no lists; 2.8's translation gives pieces host lists: the line orders,
//! gates, signals the host fence and lands, and presents show black.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub(crate) mod fence;
pub(crate) mod landing;
pub(crate) mod order;

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

use crate::families::{QueueDesc, QueuePrefix, child, newer_queue_slot};
use crate::object::{
    self, E_INVALIDARG, HRESULT, Iid, NEWER_QUEUE as L_NEWER_QUEUE, OLD, Object, PAGEABLE_IIDS,
    QUEUE as K_QUEUE, S_OK, Table, This, guid,
};

#[allow(unused_imports)] // the families test reads it here
pub(crate) use fence::FENCE;

const QUEUE_IIDS: [Iid; 4] = [
    guid(0x0ec870a6, 0x5d7e, 0x4c22, [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed]),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The queue methods by their slot in the old layout: IUnknown 3, object 4,
/// device child 1, queue 26 (12 as on PC, then console ones).
const METHODS: [(usize, *const ()); 15] = [
    (0, query as *const ()),
    (2, release as *const ()),
    (10, execute as *const ()),             // 0x50
    (11, object::ignore as *const ()),      // 0x58 set marker
    (12, object::ignore as *const ()),      // 0x60 begin event
    (13, object::ignore as *const ()),      // 0x68 end event
    (14, signal as *const ()),              // 0x70
    (15, wait as *const ()),                // 0x78
    (16, timestamp_frequency as *const ()), // 0x80
    (26, desc as *const ()),                // 0xd0
    (29, copy_page_mappings as *const ()),  // 0xe8
    (30, present as *const ()),             // 0xf0
    (32, signal2_x as *const ()),           // 0x100
    (33, execute_x as *const ()),           // 0x108
    (7, object::parent_device as *const ()),
];

const fn queue_table(newer: bool) -> [*const (); 36] {
    let mut f = if newer { child::<K_QUEUE, L_NEWER_QUEUE, 36>() } else { child::<K_QUEUE, OLD, 36>() };
    let mut i = 0;
    while i < METHODS.len() {
        let (slot, method) = METHODS[i];
        f[if newer { newer_queue_slot(slot) } else { slot }] = method;
        i += 1;
    }
    f
}

/// The queue table, old layout.
pub(crate) static QUEUE: Table<36> = Table(queue_table(false));
/// The queue table, newer layout: old slot `s >= 14` at `s + 2`
/// ([`crate::families::newer_queue_slot`]).
pub(crate) static NEWER_QUEUE: Table<36> = Table(queue_table(true));

/// The line's device slots: 8 `CreateCommandQueue`, 36 `CreateFence`, 48
/// `CreateCommandQueueX`.
pub(crate) const fn fill_device(mut f: [*const (); 160]) -> [*const (); 160] {
    f[8] = create_queue as *const (); // 0x40
    f[36] = fence::create as *const (); // 0x120
    f[48] = create_queue_x as *const (); // 0x180
    f
}

/// One of the title's queues, by the order it was made in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TitleQueue(pub u8);

/// The title's queues the design counts on (the line takes more, and says so).
pub const TITLE_QUEUES: usize = 5;

/// A title fence object (its address).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FenceRef(pub usize);

/// A host command list ready to send, recorded and closed off the submit
/// thread (translation workers, the harvest and its subscribers). Shared
/// (`Arc`) by every submission of the recording it came from: a list
/// submitted again without a reset sends the same host list again. Its
/// allocator lives with it; the landing holds what was sent until the host
/// fence passes it.
pub struct HostList {
    #[cfg(windows)]
    pub list: windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList,
    #[cfg(windows)]
    pub allocator: Option<windows::Win32::Graphics::Direct3D12::ID3D12CommandAllocator>,
}

// SAFETY: D3D12 lists and allocators are free-threaded objects; a closed
// list is only sent, never recorded into again.
unsafe impl Send for HostList {}
unsafe impl Sync for HostList {}

impl std::fmt::Debug for HostList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostList")
    }
}

/// What an entry waits for before it is sent, in [`Gate::rank`] order. The
/// submit thread only checks gates; others meet them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// The list is translated (its recording number).
    Translated { list: usize, recording: u64 },
    /// A title fence reached a value (`Queue::Wait`).
    Fence { fence: FenceRef, value: u64 },
    /// A value in title memory met a comparison (`WaitOnMemory32X/64X`).
    Value { address: u64, comparison: u32, reference: u64, wide: bool },
    /// Descriptor slots written by API calls are in place up to this epoch.
    HeapSynced(crate::descriptor::HeapEpoch),
    /// The harvest requested after the gates above were met is done, with
    /// every subscriber's work (always the last gate).
    Harvest(crate::memory::HarvestEpoch),
}

impl Gate {
    /// This gate's rank: gates are met lowest first; the harvest is last.
    pub fn rank(&self) -> usize {
        match self {
            Gate::Translated { .. } => 0,
            Gate::Fence { .. } => 1,
            Gate::Value { .. } => 2,
            Gate::HeapSynced(_) => 3,
            Gate::Harvest(_) => 4,
        }
    }
}

/// Whether `value` meets a value wait's comparison against `reference`
/// (the low halves for a 32-bit wait). The codes are the comparison
/// functions' (1 never .. 8 always, value against reference).
/// shortcut: the codes are inferred, and one not known counts as met (the
/// old core's rule).
pub(crate) fn compares(value: u64, comparison: u32, reference: u64, wide: bool) -> bool {
    let (value, reference) = if wide { (value, reference) } else { (value & 0xffff_ffff, reference & 0xffff_ffff) };
    match comparison {
        1 => false,
        2 => value < reference,
        3 => value == reference,
        4 => value <= reference,
        5 => value > reference,
        6 => value != reference,
        7 => value >= reference,
        _ => true,
    }
}

/// What landing does after a piece's host fence, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
    /// The batch's harvest (the take's epoch) has run on the card: its ring
    /// space comes back (`memory::landed`). First in a batch's landing,
    /// before its readback entries (digest section 17, protocol item 3).
    Harvested(crate::memory::HarvestEpoch),
    /// Copy readback list entry into title memory (the card copy was sent
    /// before the host fence), with the `through` of the batch's harvest
    /// take (`readback::land`). Translation writes `HarvestEpoch(0)`; the
    /// line fills it in when it takes the harvest for the batch.
    Readback(crate::memory::ReadbackIndex, crate::memory::HarvestEpoch),
    /// A harvest's readback entry (`memory::narrow`: the card results of
    /// batches sent before it), landed with its own `through` and released
    /// at once. Before the batch's `Harvested`.
    ReadbackOnce(crate::memory::ReadbackIndex, crate::memory::HarvestEpoch),
    /// A bottom-of-pipe value, stored by the CPU (`WriteValueBottomOfPipe32X/64X`).
    Value { address: u64, value: u64, wide: bool },
    /// A bottom-of-pipe timestamp (64 bits): the card's clock, or with
    /// `system` the CPU's performance counter.
    Timestamp { address: u64, system: bool },
    /// A title fence takes a value (`Queue::Signal`, `SignalX`).
    FenceSet { fence: FenceRef, value: u64 },
    /// A host list with indirect argument clamps has run: their card time
    /// and notes are read (`indirect::land`, by the list's id there).
    Clamps(u32),
}

/// Ticks per second of card timestamps: our card's work is on the CPU's
/// timeline (as in the old core).
pub(crate) const TIMESTAMP_FREQUENCY: u64 = 100_000_000;

/// A title queue: the prefix the title reads, then its place in the line.
#[repr(C)]
struct Queue {
    prefix: QueuePrefix,
    index: TitleQueue,
}

fn queue<'a>(this: This) -> &'a Queue {
    // SAFETY: called from queue methods only.
    unsafe { &*this.cast::<Queue>() }
}

/// Queues made so far.
static QUEUES: AtomicU8 = AtomicU8::new(0);

extern "system" fn create_queue(_: This, desc: *const QueueDesc, iid: *const Iid, out: *mut This) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if !object::is(iid, &QUEUE_IIDS) {
        return object::answer(K_QUEUE, iid, None, out);
    }
    if out.is_null() {
        return object::S_FALSE;
    }
    let index = QUEUES.fetch_add(1, Relaxed);
    if usize::from(index) == TITLE_QUEUES {
        tracing::warn!(queues = index + 1, "the title made more queues than the design counts on; the line takes them");
    }
    tracing::info!(kind = desc.kind, index, "command queue (new core)");
    let table = if crate::device::newer() { NEWER_QUEUE.0.as_ptr() } else { QUEUE.0.as_ptr() };
    let q = Box::new(Queue {
        prefix: QueuePrefix { object: Object::with_table(table), kind: desc.kind, desc },
        index: TitleQueue(index),
    });
    object::hand_out(K_QUEUE, q, iid, &QUEUE_IIDS, out)
}

/// The console's queue description: an engine or pipe and a queue on it in
/// place of PC's priority and node mask.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct QueueDescX {
    kind: u32,
    flags: u32,
    engine_or_pipe: u32,
    queue: u32,
}

/// `CreateCommandQueueX`: all title queues go onto one host queue, so the
/// engine does not matter.
extern "system" fn create_queue_x(this: This, desc: *const QueueDescX, iid: *const Iid, out: *mut This) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&x) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let desc = QueueDesc { kind: x.kind, priority: 0, flags: x.flags, nodes: 1 };
    create_queue(this, &desc, iid, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(K_QUEUE, iid, object::is(iid, &QUEUE_IIDS).then_some(this), out)
}
/// A released queue's entries stay in the line (they are by index).
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Queue>(this)
}

/// `ExecuteCommandLists(count, lists)`: the lists' recordings go into the
/// line behind what the queue holds. Returns at once.
extern "system" fn execute(this: This, count: u32, lists: *const This) {
    if this.is_null() || lists.is_null() {
        return;
    }
    // SAFETY: the title passes `count` lists.
    let lists = unsafe { std::slice::from_raw_parts(lists, count as usize) };
    let recorded: Vec<_> = lists.iter().filter_map(|&l| crate::list::submitted(l)).collect();
    order::submit(queue(this).index, recorded);
}
/// `ExecuteCommandListsX(count, lists, frame token, flags)`: frames are paced
/// by `frame`; the token tags the submission only.
extern "system" fn execute_x(this: This, count: u32, lists: *const This, _token: u64, _flags: u32) {
    execute(this, count, lists);
}
/// `Signal(fence, value)`: the fence takes the value once what the queue
/// was given before has run.
extern "system" fn signal(this: This, fence: This, value: u64) -> HRESULT {
    if fence.is_null() || this.is_null() {
        return E_INVALIDARG;
    }
    order::signal(queue(this).index, FenceRef(fence as usize), value);
    S_OK
}
/// `SignalX(fence, value, top-of-pipe and bottom-of-pipe settings)`: as
/// [`signal`], at the bottom of the pipe.
extern "system" fn signal2_x(this: This, fence: This, value: u64, _bottom: *const u8, _top: *const u8) -> HRESULT {
    signal(this, fence, value)
}
/// `Wait(fence, value)`: from here on the queue runs nothing it is given
/// until the fence reaches the value (how the title orders its queues).
extern "system" fn wait(this: This, fence: This, value: u64) -> HRESULT {
    if fence.is_null() || this.is_null() {
        return E_INVALIDARG;
    }
    order::wait(queue(this).index, FenceRef(fence as usize), value);
    S_OK
}
extern "system" fn timestamp_frequency(_: This, out: *mut u64) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    unsafe { out.write(TIMESTAMP_FREQUENCY) };
    S_OK
}
extern "system" fn desc(this: This, out: *mut QueueDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a description.
        unsafe { out.write(queue(this).prefix.desc) };
    }
}

/// The start of a present plane: frame token, then the plane's resources.
#[repr(C)]
struct Plane {
    token: u64,
    count: u32,
    resources: *const This,
}
/// Retail `PresentX` passes 72-byte planes: the prefix, then source and
/// destination rectangle pointers, a color space and seven option words.
#[repr(C)]
struct RetailPlane {
    prefix: Plane,
    source_rects: *const (),
    destination: *const (),
    color_space: u32,
    options: [u32; 7],
}
const _: () = assert!(size_of::<RetailPlane>() == 72);

/// What a present shows: the title's frame count and its planes' first
/// resources (the scene, and on Series S the interface over it).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PresentJob {
    pub frame: u64,
    pub base: Option<crate::resource::ResourceRef>,
    pub overlay: Option<crate::resource::ResourceRef>,
}

/// Presents so far.
static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// Presents the title made so far.
pub(crate) fn presents() -> u64 {
    PRESENTS.load(Relaxed)
}

/// `PresentX(planes, plane parameters, parameters)`: goes into the line
/// behind what the queue holds, and returns once the present before it was
/// shown (the line holds at most one frame's present ahead).
extern "system" fn present(this: This, planes: u32, plane_parameters: *const Plane, _parameters: *const u8) -> HRESULT {
    if this.is_null() {
        return E_INVALIDARG;
    }
    let first = |plane: *const Plane| -> Option<crate::resource::ResourceRef> {
        // SAFETY: the title passes its plane descriptions (null tolerated).
        let plane = unsafe { plane.as_ref() }?;
        if plane.count == 0 || plane.resources.is_null() {
            return None;
        }
        // SAFETY: the plane lists `count` resources.
        let r = unsafe { *plane.resources };
        (!r.is_null()).then_some(crate::resource::ResourceRef(r as usize))
    };
    let base = if planes > 0 { first(plane_parameters) } else { None };
    let overlay = if planes > 1 && !plane_parameters.is_null() {
        first(plane_parameters.cast::<RetailPlane>().wrapping_add(1).cast::<Plane>())
    } else {
        None
    };
    let frame = PRESENTS.fetch_add(1, Relaxed) + 1;
    if frame.is_power_of_two() {
        tracing::info!(frame, "frame presented (new core)");
    }
    order::present(queue(this).index, PresentJob { frame, base, overlay });
    S_OK
}

/// A run of destination pages: how they are mapped (0 pool pages from
/// `start` on, 1 pool page `start` each, 2 unmapped, 3 left as they are)
/// and how many.
#[repr(C)]
struct PageRange {
    kind: u32,
    start: u32,
    count: u32,
}

/// The ranges mapped from a destination address on.
#[repr(C)]
struct PageBatch {
    destination: u64,
    count: u32,
    ranges: *const PageRange,
}

/// `CopyPageMappingsBatchX(count, batches, pool, pool pages, flags)`: maps
/// pages of a pool at the batches' addresses (texture streaming).
/// shortcut: done at the call, as in the old core, not at its place in the
/// queue's order; 2.11 (streaming churn) owns when it happens.
extern "system" fn copy_page_mappings(
    _: This,
    count: u32,
    batches: *const PageBatch,
    pool: u64,
    pool_pages: u32,
    _flags: u32,
) -> HRESULT {
    const PAGE: u64 = 64 << 10;
    let (Some(map), many) = crate::resource::page_mappers() else {
        return E_INVALIDARG;
    };
    if batches.is_null() && count > 0 {
        return E_INVALIDARG;
    }
    let batches = if count == 0 { &[][..] } else {
        // SAFETY: the title passes `count` batches.
        unsafe { std::slice::from_raw_parts(batches, count as usize) }
    };
    let mut ok = true;
    let mut gathered: Vec<(u64, u64, u64)> = Vec::new();
    let mut map = |to: u64, from: u64, len: u64| match many {
        Some(_) => {
            gathered.push((to, from, len));
            true
        }
        None => map(to, from, len),
    };
    for b in batches {
        if b.ranges.is_null() {
            continue;
        }
        // SAFETY: each batch holds `count` ranges.
        let ranges = unsafe { std::slice::from_raw_parts(b.ranges, b.count as usize) };
        let mut at = b.destination;
        for r in ranges {
            let len = u64::from(r.count) * PAGE;
            let inside = |pages: u32| r.start.checked_add(pages).is_some_and(|e| e <= pool_pages);
            let source = pool + u64::from(r.start) * PAGE;
            ok &= match r.kind {
                0 if inside(r.count) => map(at, source, len),
                1 if inside(1) => (0..u64::from(r.count)).all(|k| map(at + k * PAGE, source, PAGE)),
                2 => map(at, 0, len),
                3 => true,
                _ => false,
            };
            at += len;
        }
    }
    if let Some(many) = many {
        ok &= many(&gathered);
    }
    if !ok {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(pool = format_args!("{pool:#x}"), "a page mapping failed"));
    }
    S_OK
}

/// Nanoseconds since the first call: the line's clock.
pub(crate) fn now_ns() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

/// Looks for waits that stand too long (title events on fences, the submit
/// thread in a host call); the budget line's thread calls it every second.
pub(crate) fn watch() {
    // The memory watch first: it takes no lock it could wait for, and must
    // speak even if a later look here ever stands (2.8b: two stalls went
    // unsaid because this thread parked on a spine lock at its first look).
    crate::memory::watch();
    fence::watch();
    order::watch();
    landing::watch();
    // Entries blocked on a fence are looked at again only when something
    // moves; a look a second lets their stuck check run.
    order::wake();
}

/// A recording was translated: the line may move.
pub(crate) fn translated() {
    order::wake();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_harvest_is_the_last_gate() {
        let gates = [
            Gate::Harvest(crate::memory::HarvestEpoch(1)),
            Gate::Value { address: 0, comparison: 0, reference: 0, wide: false },
            Gate::Fence { fence: FenceRef(0), value: 0 },
            Gate::Translated { list: 0, recording: 0 },
            Gate::HeapSynced(crate::descriptor::HeapEpoch(0)),
        ];
        let mut sorted = gates;
        sorted.sort_by_key(Gate::rank);
        assert!(matches!(sorted[4], Gate::Harvest(_)));
        for (i, g) in sorted.iter().enumerate() {
            assert_eq!(g.rank(), i);
        }
    }

    #[test]
    fn newer_queues_have_their_methods_two_slots_later() {
        let (old, new) = (queue_table(false), queue_table(true));
        assert_eq!(old[10], new[10]);
        assert_eq!(old[14], new[16]);
        assert_eq!(old[30], new[32]);
        assert_eq!(new[35], execute_x as *const ());
    }

    #[test]
    fn comparisons_take_the_low_half_of_narrow_waits() {
        assert!(compares(0x1_0000_0005, 3, 5, false));
        assert!(!compares(0x1_0000_0005, 3, 5, true));
        assert!(compares(7, 7, 7, true));
        assert!(!compares(6, 7, 7, true));
        assert!(!compares(0, 1, 0, true));
    }
}
