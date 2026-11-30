//! List calls written down as words: each recording method appends its
//! arguments, and copies of what they point at, to the list's stream. What
//! the calls mean is worked out later, on threads of ours (2.3:
//! [`super::translate`]). Forked from the
//! old core's `list/thin.rs` (its `Front` and its recorders); the old core's
//! translation side is not forked.
//!
//! Format: a call is a header word `op | words << 16` (the words of its
//! arguments that follow), then the arguments, then the bytes of anything
//! passed by pointer, padded to whole words. What D3D12 reads at the call is
//! copied at the call (arrays, structures, the render target and depth
//! views, whose slots the title may write again right after); what the card
//! reads when the list runs (descriptor heaps, constants in memory, upload
//! memory, indirect arguments) is named by address.

use std::sync::Arc;

use crate::object::{E_INVALIDARG, HRESULT, S_OK, This};

/// The recording side of a title list: the words of the open recording.
#[derive(Default)]
pub(crate) struct Front {
    pub(super) words: Vec<u64>,
    pub(super) calls: u64,
    pub(super) open: bool,
    /// Recordings begun (resets), so the line can tell them apart.
    pub(super) number: u64,
    /// The last closed recording: what a submission runs, every time, until
    /// the next reset.
    pub(super) closed: Option<Arc<super::Recorded>>,
    /// The pipelines this recording binds, held at the call (the title may
    /// release a pipeline once its list is recorded): `RESET` and
    /// `SET_PIPELINE` name theirs by index here (2.8).
    pub(super) held: Held,
    /// `AllocateUploadX` memory: its allocator's (D3D12: valid until the
    /// allocator is reset), shared with every recording made from it (2.8c).
    pub(super) uploads: SharedUploads,
}

/// One allocator's upload memory between its resets: held by the allocator
/// and by every recording made from it, given back when the last goes.
pub type SharedUploads = Arc<std::sync::Mutex<Uploads>>;

/// Upload memory of one allocator between resets (`AllocateUploadX`; D3D12:
/// valid until its allocator is reset): runs of whole chunks from
/// `memory::allocate_upload`, handed out in order. Given back when dropped:
/// when the allocator was reset or released AND every recording made from
/// it is gone, which for a recording sent to the card is after every batch
/// that sent it has landed (the line and the landing hold the recording
/// until then). 2.8c: one wrapping arena wrote over the uploads of lists
/// recorded once and submitted every frame.
#[derive(Debug, Default)]
pub struct Uploads {
    /// The runs: address, bytes.
    runs: Vec<(u64, u64)>,
    /// Where the next allocation may go in the last run, and its end.
    at: u64,
    end: u64,
}

impl Uploads {
    /// `bytes` at `align`: its address (None: no upload memory).
    pub(crate) fn allocate(&mut self, bytes: u64, align: u64) -> Option<u64> {
        let align = align.max(16).checked_next_power_of_two()?;
        if bytes == 0 {
            return None;
        }
        let at = self.at.checked_next_multiple_of(align)?;
        if self.end != 0 && at.checked_add(bytes)? <= self.end {
            self.at = at + bytes;
            return Some(at);
        }
        let len = bytes.checked_next_multiple_of(crate::memory::UPLOAD_CHUNK)?;
        let run = crate::memory::allocate_upload(len, align)?;
        self.runs.push((run, len));
        (self.at, self.end) = (run + bytes, run + len);
        Some(run)
    }

    /// Bytes held.
    pub fn bytes(&self) -> u64 {
        self.runs.iter().map(|r| r.1).sum()
    }
}

impl Drop for Uploads {
    fn drop(&mut self) {
        for &(at, len) in &self.runs {
            crate::memory::free_upload(at, len);
        }
    }
}

/// Pipelines a recording holds, by the index its words give
/// ([`NO_PIPELINE`]: none).
#[derive(Default, Clone)]
pub struct Held(#[cfg(windows)] pub Vec<crate::pipeline::Held>);

impl std::fmt::Debug for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(windows)]
        return write!(f, "Held({})", self.0.len());
        #[cfg(not(windows))]
        f.write_str("Held")
    }
}

impl Held {
    /// Holds `pipeline` (none if null): its index for the words.
    fn hold(&mut self, pipeline: This) -> u64 {
        #[cfg(windows)]
        if let Some(h) = crate::pipeline::hold(pipeline) {
            self.0.push(h);
            return self.0.len() as u64 - 1;
        }
        let _ = pipeline;
        NO_PIPELINE
    }

    /// The pipeline held at `index`.
    #[cfg(windows)]
    pub fn get(&self, index: u64) -> Option<&crate::pipeline::Held> {
        self.0.get(usize::try_from(index).ok()?)
    }
}

/// The held-pipeline index of a call that binds none.
pub(crate) const NO_PIPELINE: u64 = u64::MAX;

impl Front {
    /// Begins a recording with `pipeline` bound.
    pub(super) fn begin(&mut self, pipeline: This) {
        self.words.clear();
        self.calls = 0;
        self.open = true;
        self.number += 1;
        self.closed = None;
        self.held = Held::default();
        let held = self.held.hold(pipeline);
        self.put(op::RESET, &[pipeline as u64, held]);
    }

    #[inline]
    pub(super) fn put(&mut self, op: u64, args: &[u64]) {
        if !self.open {
            return;
        }
        self.calls += 1;
        self.words.push(op | (args.len() as u64) << 16);
        self.words.extend_from_slice(args);
    }

    /// [`Self::put`] of some words and then the bytes of some things.
    fn put_with(&mut self, op: u64, args: &[u64], blobs: &[&[u8]]) {
        if !self.open {
            return;
        }
        self.calls += 1;
        let at = self.words.len();
        self.words.push(0);
        self.words.extend_from_slice(args);
        for blob in blobs {
            let from = self.words.len();
            self.words.resize(from + blob.len().div_ceil(8), 0);
            // SAFETY: the words just made hold the bytes; plain data.
            unsafe { std::ptr::copy_nonoverlapping(blob.as_ptr(), self.words.as_mut_ptr().add(from).cast(), blob.len()) };
        }
        let len = (self.words.len() - at - 1) as u64;
        self.words[at] = op | len << 16;
    }
}

/// The calls of a stream: `(op, words)` each.
pub(crate) fn calls(stream: &[u64]) -> impl Iterator<Item = (u64, &[u64])> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let head = *stream.get(at)?;
        let len = (head >> 16) as usize;
        let words = stream.get(at + 1..at + 1 + len)?;
        at += 1 + len;
        Some((head & 0xffff, words))
    })
}

fn front<'a>(this: This) -> &'a mut Front {
    super::front(this)
}

/// An argument as a word.
trait Word: Copy {
    fn word(self) -> u64;
}
macro_rules! words {
    ($($t:ty),*) => { $(impl Word for $t {
        #[inline]
        fn word(self) -> u64 { self as u64 }
    })* };
}
words!(u8, u32, i32, u64, This);
impl Word for f32 {
    #[inline]
    fn word(self) -> u64 {
        u64::from(self.to_bits())
    }
}

/// The methods whose arguments are all plain values: each is written down
/// as its words, in order.
macro_rules! plain {
    ($($op:ident $name:ident ($($a:ident: $t:ty),*);)*) => {
        /// Operation numbers of the stream (2.8 reads them).
        #[allow(clippy::upper_case_acronyms, non_camel_case_types)]
        #[repr(u64)]
        pub(crate) enum Plain { $($op),* , END }
        pub(crate) mod op {
            $(pub(crate) const $op: u64 = super::Plain::$op as u64;)*
            pub(crate) const RESET: u64 = super::after(0);
            pub(crate) const UPLOAD: u64 = super::after(1);
            pub(crate) const BARRIER: u64 = super::after(2);
            pub(crate) const BARRIER_GROUPS: u64 = super::after(3);
            pub(crate) const VIEWPORTS: u64 = super::after(4);
            pub(crate) const SCISSORS: u64 = super::after(5);
            pub(crate) const BLEND_FACTOR: u64 = super::after(6);
            pub(crate) const HEAPS: u64 = super::after(7);
            pub(crate) const COMPUTE_CONSTANTS: u64 = super::after(8);
            pub(crate) const GRAPHICS_CONSTANTS: u64 = super::after(9);
            pub(crate) const INDEX_BUFFER: u64 = super::after(10);
            pub(crate) const VERTEX_BUFFERS: u64 = super::after(11);
            pub(crate) const TARGETS: u64 = super::after(12);
            pub(crate) const CLEAR_RTV: u64 = super::after(13);
            pub(crate) const CLEAR_DSV: u64 = super::after(14);
            pub(crate) const COPY_TEXTURE: u64 = super::after(15);
            pub(crate) const SET_PIPELINE: u64 = super::after(16);
        }
        $(extern "system" fn $name(this: This $(, $a: $t)*) {
            front(this).put(op::$op, &[$(Word::word($a)),*]);
        })*
    };
}

plain! {
    TOPOLOGY topology (v: u32);
    STENCIL_REF stencil_ref (v: u32);
    DEPTH_BOUNDS depth_bounds (min: f32, max: f32);
    COMPUTE_ROOT compute_root (signature: This);
    GRAPHICS_ROOT graphics_root (signature: This);
    COMPUTE_TABLE compute_table (slot: u32, handle: u64);
    GRAPHICS_TABLE graphics_table (slot: u32, handle: u64);
    COMPUTE_CONSTANT compute_constant (slot: u32, value: u32, offset: u32);
    GRAPHICS_CONSTANT graphics_constant (slot: u32, value: u32, offset: u32);
    COMPUTE_CBV compute_cbv (slot: u32, address: u64);
    GRAPHICS_CBV graphics_cbv (slot: u32, address: u64);
    COMPUTE_SRV compute_srv (slot: u32, address: u64);
    GRAPHICS_SRV graphics_srv (slot: u32, address: u64);
    COMPUTE_UAV compute_uav (slot: u32, address: u64);
    GRAPHICS_UAV graphics_uav (slot: u32, address: u64);
    DRAW draw (vertices: u32, instances: u32, first: u32, first_instance: u32);
    DRAW_INDEXED draw_indexed (indices: u32, instances: u32, first: u32, base: i32, first_instance: u32);
    DISPATCH dispatch (x: u32, y: u32, z: u32);
    DISPATCH_X dispatch_x (x: u32, y: u32, z: u32, flags: u32);
    DISPATCH_MESH dispatch_mesh (x: u32, y: u32, z: u32);
    DISPATCH_MESH_X dispatch_mesh_x (x: u32, flags: u64, indirect: u64, payload: u64);
    COPY_BUFFER copy_buffer_region (dst: This, dst_offset: u64, src: This, src_offset: u64, len: u64);
    COPY_RESOURCE copy_resource (dst: This, src: This);
    COPY_RESOURCE_X copy_resource_x (dst: This, src: This, flags: u32);
    COPY_MEMORY copy_memory (dst: u64, src: u64, len: u64, flags: u32);
    RESOLVE resolve (dst: This, dst_sub: u32, src: This, src_sub: u32, format: u32);
    BEGIN_QUERY begin_query (heap: This, kind: u32, index: u32);
    END_QUERY end_query (heap: This, kind: u32, index: u32);
    RESOLVE_QUERIES resolve_queries (heap: This, kind: u32, first: u32, count: u32, buffer: This, offset: u64);
    EXECUTE_INDIRECT execute_indirect (signature: This, max: u32, arguments: This, offset: u64, count: This, count_offset: u64);
    WRITE32 write32 (address: u64, value: u32, flush: u32, flags: u32);
    WRITE64 write64 (address: u64, value: u64, flush: u32, flags: u32);
    WAIT_VALUE wait_value (address: u64, comparison: u32, reference: u64);
    WAIT_VALUE64 wait_value64 (address: u64, comparison: u32, reference: u64);
    SYNC sync (flags: u32, control: u32, address: u64, size: u64);
}

const fn after(n: u64) -> u64 {
    Plain::END as u64 + n
}

/// The bytes of `count` things at `items` (none if null).
fn bytes_of<'a, T>(items: *const T, count: usize) -> &'a [u8] {
    if items.is_null() || count == 0 {
        return &[];
    }
    // SAFETY: the title passes `count` items.
    unsafe { std::slice::from_raw_parts(items.cast(), count * size_of::<T>()) }
}

/// Bytes of a render target or depth view's record (the old core's
/// `RtvRecord`, which 2.6 keeps): copied at the call, since the slot may be
/// written again right after.
pub(crate) const RECORD_BYTES: usize = 40;
const RECORD: usize = RECORD_BYTES.div_ceil(8);

/// A view's record as it is now (zeros for no view).
fn record(handle: u64) -> [u64; RECORD] {
    let mut words = [0u64; RECORD];
    if handle != 0 {
        // SAFETY: a descriptor slot the title passes (slots are 128 bytes).
        unsafe { std::ptr::copy_nonoverlapping(handle as *const u8, words.as_mut_ptr().cast(), RECORD_BYTES) };
    }
    words
}

/// A barrier as the title passes it to `ResourceBarrier`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Barrier {
    kind: u32,
    flags: u32,
    first: This,
    second: u64,
    last: u64,
}

/// A group of enhanced barriers: type (0 global, 1 texture, 2 buffer),
/// count, the barriers.
#[repr(C)]
#[derive(Clone, Copy)]
struct BarrierGroup {
    kind: u32,
    count: u32,
    barriers: *const u8,
}

/// Bytes of one enhanced barrier by group type: global 16, texture 64,
/// buffer 40 (the PC layouts; the console's buffer barrier is 40 bytes,
/// title+0x95e0 builds them).
const fn barrier_bytes(kind: u32) -> usize {
    match kind {
        0 => 16,
        1 => 64,
        2 => 40,
        _ => 0,
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Viewport([f32; 6]);
#[repr(C)]
#[derive(Clone, Copy)]
struct Rect([i32; 4]);
#[repr(C)]
#[derive(Clone, Copy)]
struct IndexView {
    address: u64,
    size: u32,
    format: u32,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct VertexView {
    address: u64,
    size: u32,
    stride: u32,
}
/// A copy location: resource, type, then a subresource index (type 0) or a
/// placed footprint (type 1).
#[repr(C)]
#[derive(Clone, Copy)]
struct CopyLocation {
    resource: This,
    kind: u32,
    footprint: [u64; 4],
}
const _: () = assert!(size_of::<CopyLocation>() == 48);

extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    if !barriers.is_null() {
        front(this).put_with(op::BARRIER, &[u64::from(count)], &[bytes_of(barriers, count as usize)]);
    }
    0
}
/// The enhanced barriers: the groups, then each group's barriers, copied.
extern "system" fn barrier_groups(this: This, count: u32, groups: *const BarrierGroup) {
    let groups = if groups.is_null() { &[][..] } else {
        // SAFETY: the title passes `count` groups.
        unsafe { std::slice::from_raw_parts(groups, count as usize) }
    };
    let mut blobs: Vec<&[u8]> = vec![bytes_of(groups.as_ptr(), groups.len())];
    for g in groups {
        blobs.push(bytes_of(g.barriers, g.count as usize * barrier_bytes(g.kind)));
    }
    front(this).put_with(op::BARRIER_GROUPS, &[groups.len() as u64], &blobs);
}
extern "system" fn viewports(this: This, count: u32, items: *const Viewport) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(op::VIEWPORTS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn scissors(this: This, count: u32, items: *const Rect) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(op::SCISSORS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
    let given = !factor.is_null();
    front(this).put_with(op::BLEND_FACTOR, &[u64::from(given)], &[bytes_of(factor, usize::from(given))]);
}
/// The heaps' first records (their GPU starts), read at the call through
/// each heap's own `GetGPUDescriptorHandleForHeapStart` (the title may
/// release a heap object once the list is recorded; 2.8 finds the host heap
/// by its start).
extern "system" fn heaps(this: This, count: u32, items: *const This) {
    let count = if items.is_null() { 0 } else { (count as usize).min(2) };
    let mut starts = [0u64; 2];
    for (i, start) in starts.iter_mut().enumerate().take(count) {
        // SAFETY: the title passes `count` heaps.
        let heap = unsafe { *items.add(i) };
        if !heap.is_null() {
            *start = crate::object::slot::<extern "system" fn(This) -> u64>(heap, 0x50)(heap);
        }
    }
    front(this).put(op::HEAPS, &starts[..count]);
}
fn constants(this: This, op: u64, slot: u32, count: u32, values: *const u32, offset: u32) {
    let count = if values.is_null() { 0 } else { count };
    front(this).put_with(op, &[u64::from(slot) | u64::from(offset) << 32, u64::from(count)], &[bytes_of(values, count as usize)]);
}
extern "system" fn compute_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, op::COMPUTE_CONSTANTS, slot, count, values, offset);
}
extern "system" fn graphics_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, op::GRAPHICS_CONSTANTS, slot, count, values, offset);
}
extern "system" fn index_buffer(this: This, view: *const IndexView) {
    let given = !view.is_null();
    front(this).put_with(op::INDEX_BUFFER, &[u64::from(given)], &[bytes_of(view, usize::from(given))]);
}
extern "system" fn vertex_buffers(this: This, start: u32, count: u32, views: *const VertexView) {
    let given = !views.is_null();
    front(this).put_with(
        op::VERTEX_BUFFERS,
        &[u64::from(start) | u64::from(count) << 32, u64::from(given)],
        &[bytes_of(views, count as usize)],
    );
}
extern "system" fn targets(this: This, count: u32, handles: *const u64, one_range: i32, depth: *const u64) {
    let count = if handles.is_null() { 0 } else { (count as usize).min(8) };
    // SAFETY: the title passes a handle or null.
    let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
    let mut records = [0u64; RECORD * 9];
    let mut present = 0u64;
    for i in 0..count {
        // SAFETY: the title passes `count` handles, or the first of a range
        // of views of 128 bytes.
        let handle = unsafe { if one_range != 0 { *handles + 128 * i as u64 } else { *handles.add(i) } };
        present |= u64::from(handle != 0) << i;
        records[i * RECORD..(i + 1) * RECORD].copy_from_slice(&record(handle));
    }
    records[count * RECORD..(count + 1) * RECORD].copy_from_slice(&record(depth));
    let records = &records[..(count + 1) * RECORD];
    front(this).put_with(op::TARGETS, &[count as u64, present, u64::from(depth != 0)], &[bytes_of(records.as_ptr(), records.len())]);
}
extern "system" fn clear_rtv(this: This, handle: u64, color: *const [f32; 4], count: u32, rects: *const Rect) {
    if handle == 0 || color.is_null() {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        op::CLEAR_RTV,
        &[u64::from(count)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(color, 1), bytes_of(rects, count as usize)],
    );
}
extern "system" fn clear_dsv(this: This, handle: u64, flags: u32, depth: f32, stencil: u8, count: u32, rects: *const Rect) {
    if handle == 0 {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        op::CLEAR_DSV,
        &[u64::from(count), u64::from(flags) | u64::from(stencil) << 32, Word::word(depth)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(rects, count as usize)],
    );
}
extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let boxed = !source_box.is_null();
    front(this).put_with(
        op::COPY_TEXTURE,
        &[u64::from(x) | u64::from(y) << 32, u64::from(z) | u64::from(boxed) << 32],
        &[bytes_of(dst, 1), bytes_of(src, 1), bytes_of(source_box, usize::from(boxed))],
    );
}
#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn copy_texture_region_x(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

/// `AllocateUploadX(size, alignment)`: memory the title fills and the card
/// reads when the list runs; the stream names it.
/// From the list's allocator's upload memory ([`Uploads`]); null if there is
/// none (counted, said), never memory something else may still use.
pub(super) extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    if this.is_null() || !front(this).open {
        return std::ptr::null_mut();
    }
    {
        use crate::gauges::*;
        UPLOAD_CALLS.add(1);
        UPLOAD_BYTES.add(size);
        UPLOAD_MAX_ALIGN.max(alignment);
        UPLOAD_MAX_BYTES.max(size);
    }
    if size == 0 {
        return std::ptr::null_mut();
    }
    let got = front(this).uploads.lock().unwrap_or_else(|e| e.into_inner()).allocate(size, alignment);
    let Some(at) = got else {
        // No upload memory (an allocation over 16 MiB, or 4 GiB in use).
        crate::gauges::UPLOAD_FAILED.add(1);
        static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
            tracing::error!(size, alignment, "AllocateUploadX: no upload memory, null returned (first 8 said, all counted)");
        }
        return std::ptr::null_mut();
    };
    let at = at as *mut u8;
    if !at.is_null() {
        front(this).put(op::UPLOAD, &[at as u64, size]);
    }
    at
}

pub(super) extern "system" fn close(this: This) -> HRESULT {
    super::close(this);
    S_OK
}
/// `SetPipelineState`: written down, and the pipeline's first bind queues
/// its host pipeline on the pipeline workers (`pipeline::bound`; one queue
/// push per pipeline, nothing made here).
///
/// The pipeline is held at the call (2.8: the title may release it once the
/// list is recorded); the words name it and its index in the held list.
extern "system" fn set_pipeline(this: This, pipeline: This) {
    crate::pipeline::bound(pipeline);
    let f = front(this);
    if !f.open {
        return;
    }
    let held = f.held.hold(pipeline);
    f.put(op::SET_PIPELINE, &[pipeline as u64, held]);
}

pub(super) extern "system" fn reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    crate::pipeline::bound(pipeline);
    front(this).begin(pipeline);
    super::use_allocator(this, allocator);
    S_OK
}
pub(super) extern "system" fn reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    reset(this, allocator, pipeline)
}

/// The recording methods by their slot in the old layout (the newer layout
/// moves `s >= 59` to `s + 2`; see `families`). Slots 33/34 (root
/// signatures) and 28/29 (queries) are written down too, unlike in the old
/// core, so that translation sees everything.
pub(super) const METHODS: [(usize, *const ()); 54] = [
    (9, close as *const ()),
    (10, reset as *const ()),
    (12, draw as *const ()),
    (13, draw_indexed as *const ()),
    (14, dispatch as *const ()),
    (15, copy_buffer_region as *const ()),
    (16, copy_texture_region as *const ()),
    (17, copy_resource as *const ()),
    (19, resolve as *const ()),
    (20, topology as *const ()),
    (21, viewports as *const ()),
    (22, scissors as *const ()),
    (23, blend_factor as *const ()),
    (24, stencil_ref as *const ()),
    (25, set_pipeline as *const ()),
    (26, barrier as *const ()),
    (28, begin_query as *const ()),
    (29, end_query as *const ()),
    (30, resolve_queries as *const ()),
    (32, heaps as *const ()),
    (33, compute_root as *const ()),
    (34, graphics_root as *const ()),
    (35, compute_table as *const ()),
    (36, graphics_table as *const ()),
    (37, compute_constant as *const ()),
    (38, graphics_constant as *const ()),
    (39, compute_constants as *const ()),
    (40, graphics_constants as *const ()),
    (41, compute_cbv as *const ()),
    (42, graphics_cbv as *const ()),
    (43, compute_srv as *const ()),
    (44, graphics_srv as *const ()),
    (45, compute_uav as *const ()),
    (46, graphics_uav as *const ()),
    (47, index_buffer as *const ()),
    (48, vertex_buffers as *const ()),
    (50, targets as *const ()),
    (51, clear_dsv as *const ()),
    (52, clear_rtv as *const ()),
    (59, execute_indirect as *const ()),
    (60, copy_memory as *const ()),
    (68, depth_bounds as *const ()),
    (69, write32 as *const ()),
    (70, write64 as *const ()),
    (71, wait_value as *const ()),
    (72, wait_value64 as *const ()),
    (78, dispatch_x as *const ()),
    (83, copy_texture_region_x as *const ()),
    (84, copy_resource_x as *const ()),
    (98, dispatch_mesh_x as *const ()),
    (127, dispatch_mesh as *const ()),
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, reset_x as *const ()),
];

/// The newer layout's own slots: 146 the enhanced barrier, 148
/// `AllocateUploadX`, 142 (purpose unknown, from the title's state flush
/// with its result unused; ignored as in the old core).
pub(super) const NEWER_METHODS: [(usize, *const ()); 3] = [
    (142, crate::object::ignore as *const ()),
    (146, barrier_groups as *const ()),
    (148, allocate_upload as *const ()),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_gives_back_what_was_written() {
        let mut f = Front::default();
        f.begin(std::ptr::null());
        f.put(op::WRITE32, &[0x1000, 7, 0, 0]);
        f.put_with(op::VIEWPORTS, &[1], &[&[1u8, 2, 3]]);
        let got: Vec<(u64, Vec<u64>)> = calls(&f.words).map(|(o, w)| (o, w.to_vec())).collect();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], (op::RESET, vec![0, NO_PIPELINE]));
        assert_eq!(got[1], (op::WRITE32, vec![0x1000, 7, 0, 0]));
        assert_eq!(got[2].0, op::VIEWPORTS);
        assert_eq!(got[2].1, vec![1, 0x0003_0201]);
        assert_eq!(f.calls, 3);
    }

    #[test]
    fn a_closed_front_writes_nothing() {
        let mut f = Front::default();
        f.put(op::DRAW, &[1, 1, 0, 0]);
        assert!(f.words.is_empty());
    }
}
