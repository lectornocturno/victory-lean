//! The title's descriptor heaps and the device methods that write them.
//!
//! A heap is title memory (or ours, when the title gives none) holding the
//! old core's records at the old strides: views 32 bytes, samplers 16,
//! render targets and depth 128. Handles are plain addresses, CPU and GPU
//! alike, as on the console. A view method writes the record (on the
//! title's thread: a few stores) and marks the slot in the heap's `asked`
//! set; nothing host-side happens on the title's thread but the bind of the
//! view's memory into the mirror (`memory::make_resident`, so the harvest
//! that carries the slot also carries the memory). The diff worker makes the
//! host slots (`super::sync`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use super::record::{self, View};
use crate::object::{self, DESCRIPTOR_HEAP, E_INVALIDARG, HRESULT, Iid, Object, PAGEABLE_IIDS, This, guid};
use crate::resource::sizes::Memory;

pub(crate) const HEAP_IIDS: [Iid; 4] = [
    guid(0x8efb471d, 0x616c, 0x4f49, [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51]),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

pub const VIEWS_KIND: u32 = 0;
pub const SAMPLERS: u32 = 1;
const SHADER_VISIBLE: u32 = 1;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapDesc {
    pub kind: u32,
    pub count: u32,
    pub flags: u32,
    pub nodes: u32,
}

/// Newer titles pass the description followed by memory of their own for
/// the descriptors: an address and its size, or a null address.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Placement {
    address: u64,
    size: u64,
}

/// Bytes per descriptor, by heap type (views, samplers, render targets,
/// depth): the old core's record sizes, which the title copies by.
pub fn increment(kind: u32) -> Option<u32> {
    [32, 16, 128, 128].get(kind as usize).copied()
}

/// A set of a heap's slots, a bit each, without a lock (forked from the old
/// core's `descriptor/host.rs` `Slots`), with a summary bit per word and a
/// count, so taking a few slots of a million walks some hundred words.
pub(crate) struct Slots {
    bits: Box<[AtomicU64]>,
    /// Bit `w` of word `w / 64`: word `w` of `bits` may be non-zero.
    summary: Box<[AtomicU64]>,
    count: AtomicU64,
}

impl Slots {
    pub fn new(count: usize) -> Self {
        let words = count.div_ceil(64);
        Slots {
            bits: (0..words).map(|_| AtomicU64::new(0)).collect(),
            summary: (0..words.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            count: AtomicU64::new(0),
        }
    }

    pub fn put(&self, slot: u32) {
        let w = slot as usize / 64;
        if let Some(bits) = self.bits.get(w) {
            // (Mostly in already where a slot is put at every make: two
            // loads, not three locked operations. The summary bit is looked
            // at too: whoever set the slot's bit may not have set it yet,
            // and a taker that comes after this put returns must find the
            // slot. A taker that swaps the word meanwhile takes it.)
            if bits.load(Ordering::Acquire) & 1 << (slot % 64) != 0 {
                if self.summary[w / 64].load(Ordering::Acquire) & 1 << (w % 64) == 0 {
                    self.summary[w / 64].fetch_or(1 << (w % 64), Ordering::AcqRel);
                }
                return;
            }
            if bits.fetch_or(1 << (slot % 64), Ordering::AcqRel) & 1 << (slot % 64) == 0 {
                self.count.fetch_add(1, Ordering::AcqRel);
            }
            // After the bit: a taker that clears the summary bit first finds
            // the word's bit on its walk, or sees this summary bit next time.
            self.summary[w / 64].fetch_or(1 << (w % 64), Ordering::AcqRel);
        }
    }

    /// How many are in (without a walk).
    pub fn len(&self) -> u64 {
        self.count.load(Ordering::Acquire)
    }

    pub fn remove(&self, slot: u32) {
        if let Some(bits) = self.bits.get(slot as usize / 64)
            // (Mostly not in: a load, not a locked operation, per slot made.)
            && bits.load(Ordering::Acquire) & 1 << (slot % 64) != 0
            && bits.fetch_and(!(1 << (slot % 64)), Ordering::AcqRel) & 1 << (slot % 64) != 0
        {
            self.count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub fn contains(&self, slot: u32) -> bool {
        self.bits.get(slot as usize / 64).is_some_and(|b| b.load(Ordering::Acquire) & 1 << (slot % 64) != 0)
    }

    /// All of them, in order, and none is left.
    pub fn take(&self) -> Vec<u32> {
        let mut out = Vec::new();
        if self.len() == 0 {
            return out;
        }
        for (s, summary) in self.summary.iter().enumerate() {
            if summary.load(Ordering::Acquire) == 0 {
                continue;
            }
            let mut words = summary.swap(0, Ordering::AcqRel);
            while words != 0 {
                let n = s * 64 + words.trailing_zeros() as usize;
                words &= words - 1;
                let mut b = self.bits[n].swap(0, Ordering::AcqRel);
                self.count.fetch_sub(u64::from(b.count_ones()), Ordering::AcqRel);
                while b != 0 {
                    out.push(n as u32 * 64 + b.trailing_zeros());
                    b &= b - 1;
                }
            }
        }
        out
    }

    /// All of them, in order (left in).
    pub fn all(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for (n, bits) in self.bits.iter().enumerate() {
            let mut b = bits.load(Ordering::Acquire);
            while b != 0 {
                out.push(n as u32 * 64 + b.trailing_zeros());
                b &= b - 1;
            }
        }
        out
    }
}

/// One title descriptor heap: its description, where its records are, the
/// slots written by API since the diff worker last took them, and (for
/// shader-visible view and sampler heaps) its host heap.
pub(crate) struct TitleHeap {
    pub desc: HeapDesc,
    /// The first record (title memory, or `memory`).
    pub start: u64,
    pub size: u64,
    pub step: u32,
    /// Ours, when the title gave no memory of its own.
    _memory: Owned,
    /// Whether the title placed it in its own memory (then the mirror binds
    /// it, so the harvest sees records the title copies as bytes).
    pub placed: bool,
    /// What the spine held the heap's memory as when it was made (the
    /// descriptor line: private write-watched memory has 4 KiB dirty pages,
    /// view memory whole 64 KiB tiles; its start modulo 64 KiB is `start`'s).
    pub region: &'static str,
    /// How the harvest sees the records the title copies as bytes ([`Watch`]).
    pub watch: Watch,
    /// Slots written by a view method or a descriptor copy since the diff
    /// worker last took them.
    pub asked: Slots,
    /// Records (index ranges, in order) with a byte in a dirty part that no
    /// round has compared yet: what a pre-round was handed and did not get
    /// to (a harvest was asked for, the host heap is not made yet, a job
    /// panicked), and all of a placed heap until its first sync. The next
    /// rounds compare them; a harvest's sync leaves none. Only the harvest
    /// worker's rounds change it (`sync::round`).
    pub left: std::sync::Mutex<Vec<(u32, u32)>>,
    /// The host heap, made at the first sync that has work for it (a host
    /// view heap of a million slots is made late, as the old core does).
    #[cfg(windows)]
    pub host: std::sync::OnceLock<Option<super::host::HostHeap>>,
}

impl TitleHeap {
    /// Whether shaders read this heap (a shader-visible view or sampler heap).
    pub fn visible(&self) -> bool {
        self.desc.flags & SHADER_VISIBLE != 0 && matches!(self.desc.kind, VIEWS_KIND | SAMPLERS)
    }

    pub fn samplers(&self) -> bool {
        self.desc.kind == SAMPLERS
    }

    pub fn end(&self) -> u64 {
        self.start + self.size
    }

    /// The slot of `handle`, if it lies in this heap.
    pub fn index(&self, handle: u64) -> Option<u32> {
        let at = handle.checked_sub(self.start)?;
        let index = at / u64::from(self.step);
        (index < u64::from(self.desc.count)).then_some(index as u32)
    }

    /// The handle of slot `index`.
    pub fn handle(&self, index: u32) -> u64 {
        self.start + u64::from(index) * u64::from(self.step)
    }
}

/// How the memory of a placed heap that shaders read reaches the diff
/// worker. Its dirty tiles must come with the harvest either way; nothing on
/// the card is known to read the heap's own bytes (shaders read the **host**
/// heap), so binding it into the mirror only costs page copies and mirror
/// room.
#[derive(Debug)]
pub(crate) enum Watch {
    /// Not watched: memory of ours, a heap shaders do not read, or memory
    /// the spine does not know.
    None,
    /// Bound into the mirror (the default: today's behaviour). Its dirty
    /// tiles are copied to the card at every harvest.
    Bound,
    /// Tracked by the spine and **not** bound (`VICTORY_HEAP_TRACKED=1`):
    /// its dirty tiles reach the subscribers and nothing is copied.
    /// Whatever does need some of its bytes on the card (a view over heap
    /// memory, a root view, a copy) binds exactly those tiles when it is
    /// made, as for any other title memory (`descriptor::bind_for`,
    /// translation's `mirror`).
    Tracked(crate::memory::Tracked),
}

impl Watch {
    /// Watches `[start, start + size)`: tracked only, or bound.
    pub(crate) fn of(start: u64, size: u64, tracked: bool) -> Watch {
        if tracked {
            match crate::memory::track(start, size) {
                Some(t) => Watch::Tracked(t),
                None => Watch::None,
            }
        } else if crate::memory::make_resident_as(start, size, crate::memory::asks::Asker::DescriptorHeap) {
            Watch::Bound
        } else {
            Watch::None
        }
    }

    pub(crate) fn name(&self) -> &'static str {
        match self {
            Watch::None => "unwatched",
            Watch::Bound => "bound",
            Watch::Tracked(_) => "tracked",
        }
    }
}

impl Drop for TitleHeap {
    fn drop(&mut self) {
        // (Noted at creation for a placed heap shaders read.)
        if self.placed && self.visible() {
            forget_heap_range(self.start, self.end());
        }
        if let Watch::Tracked(t) = std::mem::replace(&mut self.watch, Watch::None) {
            crate::memory::untrack(t);
        }
    }
}

/// Whether placed heaps are tracked and not bound (`VICTORY_HEAP_TRACKED=1`;
/// off by default: bound, as before).
///
/// shortcut: a switch, not yet proven by an A/B house pair. For the PM to
/// confirm after it: then it becomes the default, or goes (ledger).
fn heap_tracked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_HEAP_TRACKED").is_ok_and(|v| v == "1"))
}

/// The memory of the placed heaps shaders read, for [`over_heap`] (a few
/// loads on the caller's thread). A range goes when its heap is dropped.
static HEAP_RANGES: [(AtomicU64, AtomicU64); 16] = [const { (AtomicU64::new(0), AtomicU64::new(0)) }; 16];
/// Ranges noted now, and the lowest start and highest end ever noted: a
/// look that cannot touch any heap is one load or three.
static HEAP_NOTED: AtomicU64 = AtomicU64::new(0);
static HEAP_SPAN: (AtomicU64, AtomicU64) = (AtomicU64::new(u64::MAX), AtomicU64::new(0));
/// Placed heaps whose memory found no place among [`HEAP_RANGES`]: readers
/// of their bytes are **not** counted (said once in the log, and on the
/// descriptor line: a 0 there is not proof while this is not 0).
pub(crate) static HEAP_RANGES_FULL: AtomicU64 = AtomicU64::new(0);
static HEAP_RANGES_CHANGE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn note_heap_range(start: u64, end: u64) {
    let _change = HEAP_RANGES_CHANGE.lock().unwrap_or_else(|e| e.into_inner());
    let Some((s, e)) = HEAP_RANGES.iter().find(|(_, e)| e.load(Ordering::Acquire) == 0) else {
        if HEAP_RANGES_FULL.fetch_add(1, Ordering::Relaxed) == 0 {
            tracing::warn!(heaps = HEAP_RANGES.len(), "descriptor: more placed heaps than are noted for the count of readers of heap memory; readers of this heap's bytes are not counted");
        }
        return;
    };
    HEAP_SPAN.0.fetch_min(start, Ordering::AcqRel);
    HEAP_SPAN.1.fetch_max(end, Ordering::AcqRel);
    // (The end last: a reader takes a range only once both are there.)
    s.store(start, Ordering::Release);
    e.store(end, Ordering::Release);
    HEAP_NOTED.fetch_add(1, Ordering::AcqRel);
}

/// The heap at `[start, end)` is gone: memory that comes at these addresses
/// later is not heap memory.
fn forget_heap_range(start: u64, end: u64) {
    let _change = HEAP_RANGES_CHANGE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, e)) = HEAP_RANGES.iter().find(|(s, e)| e.load(Ordering::Acquire) == end && s.load(Ordering::Acquire) == start) {
        e.store(0, Ordering::Release);
        HEAP_NOTED.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Readers of a placed heap's own bytes on the card, since the start, by
/// who needs them there: [`OVER_VIEWS`] views made by a view method over
/// heap memory, [`OVER_RECORDS`] views the sync made of mirror memory that
/// is heap memory (records copied as bytes included), [`OVER_ROOTS`] root
/// views, vertex and index views bound by translation, [`OVER_COPIES`] title
/// buffer copies from or to it. None is known; what the
/// `VICTORY_HEAP_TRACKED` decision rests on (with the heap tracked each of
/// them binds the tiles it needs).
pub(crate) static OVER_HEAP: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
pub(crate) const OVER_VIEWS: usize = 0;
pub(crate) const OVER_RECORDS: usize = 1;
pub(crate) const OVER_ROOTS: usize = 2;
pub(crate) const OVER_COPIES: usize = 3;

/// Counts a reader of kind `who` if `[address, address + bytes)` touches the
/// memory of a placed heap shaders read.
#[inline]
pub(crate) fn count_over_heap(who: usize, address: u64, bytes: u64) {
    if over_heap(address, bytes) {
        OVER_HEAP[who].fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether `[address, address + bytes)` touches the memory of a placed heap
/// shaders read.
pub(crate) fn over_heap(address: u64, bytes: u64) -> bool {
    if HEAP_NOTED.load(Ordering::Acquire) == 0 {
        return false;
    }
    let to = address.saturating_add(bytes);
    if address >= HEAP_SPAN.1.load(Ordering::Acquire) || to <= HEAP_SPAN.0.load(Ordering::Acquire) {
        return false;
    }
    HEAP_RANGES.iter().any(|(s, e)| {
        let end = e.load(Ordering::Acquire);
        end != 0 && address < end && to > s.load(Ordering::Acquire)
    })
}

/// Heap memory of ours (freed with the heap; only its address is shared).
struct Owned(#[allow(dead_code)] Option<Memory>);
// SAFETY: the memory is only freed on drop; the records in it are read and
// written through raw addresses, as title memory is.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

/// Every live heap that shaders read, held while a method or the diff
/// worker uses one. Read on every view write; written when heaps come and go.
static HEAPS: RwLock<Vec<Arc<TitleHeap>>> = RwLock::new(Vec::new());

/// Heaps the title released, kept until every batch sent before the release
/// has landed (as `host::RETIRED`): the host value that lands them, heap.
static RETIRED: std::sync::Mutex<Vec<(u64, Arc<TitleHeap>)>> = std::sync::Mutex::new(Vec::new());

/// Slot writes by API since the start (view methods and copies into heaps
/// shaders read): [`super::synced`] compares against it.
pub(crate) static WRITTEN: AtomicU64 = AtomicU64::new(0);

/// View methods called (any heap, any thread), since the start.
pub(crate) static VIEW_CALLS: AtomicU64 = AtomicU64::new(0);

/// The shader-visible heaps now.
pub(crate) fn visible_heaps() -> Vec<Arc<TitleHeap>> {
    HEAPS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The heap holding `handle` and the slot it names.
pub(crate) fn find(handle: u64) -> Option<(Arc<TitleHeap>, u32)> {
    let heaps = HEAPS.read().unwrap_or_else(|e| e.into_inner());
    heaps.iter().find_map(|h| Some((h.clone(), h.index(handle)?)))
}

/// Lets go of retired heaps older than a few frames.
pub(crate) fn sweep_retired() {
    let landed = crate::line::landing::landed();
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).retain(|(at, _)| landed < *at);
}

/// The slot at `handle` was written by API: the diff worker makes it.
fn asked(handle: u64) {
    let heaps = HEAPS.read().unwrap_or_else(|e| e.into_inner());
    if let Some((h, index)) = heaps.iter().find_map(|h| Some((h, h.index(handle)?))) {
        h.asked.put(index);
        WRITTEN.fetch_add(1, Ordering::Relaxed);
    }
}

#[repr(C)]
struct DescriptorHeap {
    object: Object,
    heap: Arc<TitleHeap>,
}

impl Drop for DescriptorHeap {
    fn drop(&mut self) {
        let mut heaps = HEAPS.write().unwrap_or_else(|e| e.into_inner());
        let before = heaps.len();
        heaps.retain(|h| !Arc::ptr_eq(h, &self.heap));
        if heaps.len() != before {
            RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push((crate::line::order::sent() + 1, self.heap.clone()));
        }
    }
}

fn this_heap<'a>(this: This) -> &'a DescriptorHeap {
    // SAFETY: called from descriptor heap methods only.
    unsafe { &*this.cast::<DescriptorHeap>() }
}

/// Device method 0x70.
pub(crate) extern "system" fn create_heap(_: This, desc_ptr: *const HeapDesc, iid: *const Iid, out: *mut This) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc_ptr.as_ref() }) else {
        return E_INVALIDARG;
    };
    let Some(step) = increment(desc.kind) else {
        return E_INVALIDARG;
    };
    let size = u64::from(step) * u64::from(desc.count.max(1));
    // SAFETY: read only as a hint, as the old core does: a title passing the
    // plain description has its own stack or data after it.
    let placement = unsafe { desc_ptr.add(1).cast::<Placement>().read_unaligned() };
    // shortcut: a placement is recognised by its size matching the count
    // (the old core's rule; the plain and extended descriptions share the
    // slot and the interface version).
    let placed = placement.address != 0 && placement.size == size;
    let (start, memory) = if placed {
        if placement.address.checked_add(size).is_none() {
            return E_INVALIDARG;
        }
        (placement.address, None)
    } else {
        match Memory::zeroed(size, 64) {
            Ok(memory) => (memory.address(), Some(memory)),
            Err(hr) => return hr,
        }
    };
    super::subscribe();
    let region = if placed { crate::memory::region_kind_name(start) } else { "ours" };
    let visible = desc.flags & SHADER_VISIBLE != 0 && matches!(desc.kind, VIEWS_KIND | SAMPLERS);
    // Watched from creation, so records the title copies as bytes reach the
    // diff worker through the harvest: bound into the mirror, or (behind the
    // switch) tracked only.
    let watch = if visible && placed { Watch::of(start, size, heap_tracked()) } else { Watch::None };
    if visible && placed {
        if matches!(watch, Watch::None) {
            tracing::warn!("descriptor heap neither bound into the mirror nor tracked: records copied as bytes are not seen");
        }
        note_heap_range(start, start + size);
    }
    let heap = Arc::new(TitleHeap {
        desc,
        start,
        size,
        step,
        _memory: Owned(memory),
        placed,
        region,
        watch,
        asked: Slots::new(desc.count as usize),
        // A placed heap holds whatever the title wrote there before it made
        // the heap: all of it is compared at its first sync, whatever the
        // harvest finds dirty then.
        left: std::sync::Mutex::new(if visible && placed { vec![(0, desc.count)] } else { Vec::new() }),
        #[cfg(windows)]
        host: std::sync::OnceLock::new(),
    });
    tracing::info!(
        kind = desc.kind,
        count = desc.count,
        flags = desc.flags,
        placed,
        region,
        start_mod_64k = start % crate::memory::TILE,
        watch = heap.watch.name(),
        "descriptor heap"
    );
    if heap.visible() {
        HEAPS.write().unwrap_or_else(|e| e.into_inner()).push(heap.clone());
    }
    let boxed = Box::new(DescriptorHeap { object: Object::new(&super::DESCRIPTOR_HEAP), heap });
    object::hand_out(DESCRIPTOR_HEAP, boxed, iid, &HEAP_IIDS, out)
}

pub(crate) extern "system" fn heap_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(DESCRIPTOR_HEAP, iid, object::is(iid, &HEAP_IIDS).then_some(this), out)
}
pub(crate) extern "system" fn heap_release(this: This) -> u32 {
    object::release_boxed::<DescriptorHeap>(this)
}
pub(crate) extern "system" fn heap_desc(this: This, out: *mut HeapDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a description.
        unsafe { out.write(this_heap(this).heap.desc) };
    }
}
/// The same address for the CPU and the GPU start.
pub(crate) extern "system" fn heap_start(this: This) -> u64 {
    this_heap(this).heap.start
}

// ---- Views ----

/// Device method 0x78.
pub(crate) extern "system" fn increment_size(_: This, kind: u32) -> u32 {
    increment(kind).unwrap_or(0)
}

/// A description of `N` words, if the title passes one.
fn words<const N: usize>(desc: *const [u32; N]) -> Option<[u32; N]> {
    // SAFETY: the title passes a description or null.
    (!desc.is_null()).then(|| unsafe { desc.read_unaligned() })
}

/// Writes `view`'s record at `handle`, binds the memory it shows, and asks
/// for its host slot.
fn put(handle: u64, view: View) {
    if handle == 0 {
        return;
    }
    VIEW_CALLS.fetch_add(1, Ordering::Relaxed);
    super::bind_for(&view);
    record::write(handle, view);
    asked(handle);
}

pub(crate) extern "system" fn create_cbv(_: This, desc: *const [u32; 4], handle: u64) {
    if let Some([lo, hi, size, _]) = words(desc) {
        put(handle, View::Constant(u64::from(lo) | u64::from(hi) << 32, size));
    }
}

pub(crate) extern "system" fn create_srv(_: This, resource: This, desc: *const [u32; 10], handle: u64) {
    put(handle, View::Shader(resource as usize, words(desc)));
}

pub(crate) extern "system" fn create_uav(_: This, resource: This, counter: This, desc: *const [u32; 10], handle: u64) {
    put(handle, View::Unordered(resource as usize, counter as usize, words(desc)));
}

/// Device methods 0x230 and 0x238: views of memory the title placed itself,
/// `(resource desc, view desc, handle)`.
pub(crate) extern "system" fn create_placed_srv(_: This, resource: *const [u32; 14], desc: *const [u32; 16], handle: u64) {
    if let (Some(resource), Some(desc)) = (words(resource), words(desc)) {
        put(handle, View::Placed(false, resource, desc));
    }
}

pub(crate) extern "system" fn create_placed_uav(_: This, resource: *const [u32; 14], desc: *const [u32; 16], handle: u64) {
    if let (Some(resource), Some(desc)) = (words(resource), words(desc)) {
        put(handle, View::Placed(true, resource, desc));
    }
}

pub(crate) extern "system" fn create_sampler(_: This, desc: *const [u32; 13], handle: u64) {
    if let Some(desc) = words(desc) {
        put(handle, View::Sampler(desc));
    }
}

/// Device method 0x1e8.
pub(crate) extern "system" fn create_sampler_x(_: This, desc: *const [u32; 27], handle: u64) {
    if let Some(desc) = words(desc) {
        put(handle, View::ConsoleSampler(desc));
    }
}

/// Render target and depth views are records only (2.8 makes host views at
/// the list from them).
pub(crate) extern "system" fn create_rtv(_: This, resource: This, desc: *const [u32; 6], handle: u64) {
    record::write_rtv(handle, resource, words(desc), false);
}

pub(crate) extern "system" fn create_dsv(_: This, resource: This, desc: *const [u32; 6], handle: u64) {
    record::write_rtv(handle, resource, words(desc), true);
}

/// Device method: `count` descriptors of `kind` from `src` to `dst`, as
/// bytes (records carry their views), then the destinations are asked for.
pub(crate) extern "system" fn copy_simple(_: This, count: u32, dst: u64, src: u64, kind: u32) {
    let Some(step) = increment(kind).map(u64::from) else {
        return;
    };
    if dst == 0 || src == 0 {
        return;
    }
    // SAFETY: both ranges are descriptor slots the title owns.
    unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, (u64::from(count) * step) as usize) };
    for i in 0..u64::from(count) {
        asked(dst + i * step);
    }
}

/// Device method: ranges of descriptors gathered from the sources and
/// scattered to the destinations, in order.
#[allow(clippy::too_many_arguments)] // the method's own arguments
pub(crate) extern "system" fn copy(
    _: This,
    dst_ranges: u32,
    dst_starts: *const u64,
    dst_sizes: *const u32,
    src_ranges: u32,
    src_starts: *const u64,
    src_sizes: *const u32,
    kind: u32,
) {
    let Some(step) = increment(kind) else {
        return;
    };
    if dst_starts.is_null() || src_starts.is_null() {
        return;
    }
    let ranges = |n: u32, starts: *const u64, sizes: *const u32| -> Vec<(u64, u32)> {
        (0..n as usize)
            // SAFETY: the title passes `n` starts and sizes (or null sizes).
            .map(|i| unsafe { (*starts.add(i), if sizes.is_null() { 1 } else { *sizes.add(i) }) })
            .collect()
    };
    let src = ranges(src_ranges, src_starts, src_sizes);
    let mut dst = ranges(dst_ranges, dst_starts, dst_sizes).into_iter();
    let (mut to, mut room) = dst.next().unwrap_or((0, 0));
    for (mut from, mut left) in src {
        while left > 0 {
            while room == 0 {
                let Some(next) = dst.next() else { return };
                (to, room) = next;
            }
            let n = left.min(room);
            copy_simple(std::ptr::null(), n, to, from, kind);
            let bytes = u64::from(n) * u64::from(step);
            (to, from, room, left) = (to + bytes, from + bytes, room - n, left - n);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{S_OK, slot};

    #[repr(C)]
    struct Extended(HeapDesc, Placement);

    fn create(desc: HeapDesc, placement: Placement, out: &mut This) -> HRESULT {
        let extended = Extended(desc, placement);
        create_heap(std::ptr::null(), &extended.0, &HEAP_IIDS[0], out)
    }

    #[test]
    fn heaps_hold_count_descriptors_and_api_writes_ask_for_their_slots() {
        let desc = HeapDesc { kind: VIEWS_KIND, count: 1000, flags: SHADER_VISIBLE, nodes: 0 };
        let mut h: This = std::ptr::null();
        assert_eq!(create(desc, Placement { address: 0, size: 0 }, &mut h), S_OK);
        let cpu = slot::<extern "system" fn(This) -> u64>(h, 0x48)(h);
        assert_eq!(slot::<extern "system" fn(This) -> u64>(h, 0x50)(h), cpu);
        assert_eq!(cpu % 64, 0);
        let (heap, index) = find(cpu + 5 * 32 + 4).expect("found");
        assert_eq!(index, 5);
        create_cbv(std::ptr::null(), &[0x1000, 1, 256, 0], cpu + 7 * 32);
        copy_simple(std::ptr::null(), 2, cpu + 9 * 32, cpu + 7 * 32, VIEWS_KIND);
        assert_eq!(heap.asked.take(), vec![7, 9, 10]);
        assert_eq!(record::view(cpu + 9 * 32), Some(View::Constant(0x1_0000_1000, 256)));
        assert!(heap.asked.take().is_empty());
        drop(heap);
        slot::<extern "system" fn(This) -> u32>(h, 0x10)(h);
        assert!(find(cpu).is_none(), "released heaps leave the list");
    }

    #[test]
    fn placed_heaps_start_at_the_title_memory() {
        let mut memory = vec![0u8; 64 * 32];
        let address = memory.as_mut_ptr() as u64;
        let desc = HeapDesc { kind: VIEWS_KIND, count: 64, flags: 0, nodes: 1 };
        let mut h = std::ptr::null();
        assert_eq!(create(desc, Placement { address, size: 64 * 32 }, &mut h), S_OK);
        assert_eq!(slot::<extern "system" fn(This) -> u64>(h, 0x48)(h), address);
        assert_eq!(create(desc, Placement { address, size: 7 }, &mut h), S_OK);
        assert_ne!(slot::<extern "system" fn(This) -> u64>(h, 0x48)(h), address);
    }

    /// Behind the switch a placed heap is tracked by the spine, not bound:
    /// its tiles are watched (their dirty runs reach the subscribers) and
    /// none of it is in the mirror; letting the heap go lets the tiles go.
    #[test]
    fn a_tracked_heap_is_watched_and_not_bound() {
        use crate::memory::TILE;
        // Title memory of the test's own, on tiles.
        let memory = vec![0u8; 6 * TILE as usize];
        let start = (memory.as_ptr() as u64).next_multiple_of(TILE);
        let size = 4 * TILE;
        crate::memory::title_memory_allocated(start as usize, size as usize);
        // A heap 8 bytes into the region (heaps start where the title puts them).
        let watch = Watch::of(start + 8, size - 8, true);
        let Watch::Tracked(t) = &watch else { panic!("{watch:?}") };
        assert_eq!(t.tiles(), 4, "every tile with a byte of the heap");
        assert_eq!(watch.name(), "tracked");
        assert!(crate::memory::locate(start + 8, 64).is_none(), "not in the mirror");
        // Its memory is known for the count of readers of it.
        note_heap_range(start + 8, start + size);
        assert!(over_heap(start + 100, 16));
        assert!(over_heap(start, 16), "a view that reaches into it");
        assert!(!over_heap(start, 8));
        assert!(!over_heap(start + size, 64));
        let before = OVER_HEAP[OVER_ROOTS].load(Ordering::Relaxed);
        count_over_heap(OVER_ROOTS, start + 64, 256);
        count_over_heap(OVER_ROOTS, start + size, 256);
        assert_eq!(OVER_HEAP[OVER_ROOTS].load(Ordering::Relaxed), before + 1, "a root view over heap memory is counted, one beside it is not");
        // The heap goes: its tiles are given back (the token is taken by the drop).
        let heap = TitleHeap {
            desc: HeapDesc { kind: VIEWS_KIND, count: 1, flags: SHADER_VISIBLE, nodes: 0 },
            start: start + 8,
            size: size - 8,
            step: 32,
            _memory: Owned(None),
            placed: true,
            region: "private write-watched",
            watch,
            asked: Slots::new(1),
            left: std::sync::Mutex::new(Vec::new()),
            #[cfg(windows)]
            host: std::sync::OnceLock::new(),
        };
        // (Tracked twice, as two heaps over one memory would: one drop leaves it tracked.)
        let again = crate::memory::track(start + 8, size - 8).expect("tracked");
        let tracked = || [0, 3].map(|tile| crate::memory::is_tracked(start + tile * TILE));
        assert_eq!(tracked(), [true, true]);
        drop(heap);
        assert_eq!(tracked(), [true, true], "still asked for once");
        // Review 1: the heap's range went with it (memory that comes there
        // later is not counted as heap memory).
        assert!(!over_heap(start + 100, 16), "a released heap's memory is heap memory no more");
        crate::memory::untrack(again);
        assert_eq!(tracked(), [false, false], "the last ask gone: its tiles are tracked no more");
        // Memory the spine does not know cannot be tracked (the heap warns).
        assert!(matches!(Watch::of(0x7000_0000_0000, TILE, true), Watch::None));
        crate::memory::title_memory_freed(start as usize, size as usize);
        drop(memory);
    }

    #[test]
    fn slot_sets() {
        let s = Slots::new(200);
        for i in [3, 64, 199, 3] {
            s.put(i);
        }
        s.remove(64);
        s.remove(64);
        s.put(130);
        s.remove(130);
        assert_eq!(s.len(), 2);
        assert_eq!(s.all(), vec![3, 199]);
        assert_eq!(s.take(), vec![3, 199]);
        assert_eq!(s.len(), 0);
        assert!(s.take().is_empty());
    }
}
