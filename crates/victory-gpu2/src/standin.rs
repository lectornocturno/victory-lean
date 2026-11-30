//! Stand-ins for the families that sessions 2.4-2.7 write, so that the title
//! boots on the line of session 2.3 before they exist. **Every item here is
//! a shortcut** (ledger, `docs/phase2-ledger.md`), and the file goes once
//! its last item has moved to the module that owns it:
//!
//! | Here | Owner who replaces it |
//! |---|---|
//! | resources and heaps as title objects only, no host copy | 2.5 (`resource`, `texture`) |
//! | descriptor heaps as title memory; view creation writes nothing; copies are byte copies | 2.6 (`descriptor`) |
//! | pipelines as title objects only, nothing made on the host | 2.7 (`pipeline`) |
//! | page pools registered, nothing more | 2.4 (`memory`) |
//! | upload memory from one wrapping arena | 2.4 (`memory::allocate_upload`) |
//!
//! Each owner's `fill_device` runs after this one's ([`fill_device`] is
//! chained first in `device::FUNCTIONS`), so a slot an owner writes wins
//! over the stand-in without editing this file; the owner then deletes the
//! stand-in and its ledger row.
//!
//! The stand-ins are forked from the old core (`victory-gpu/src/resource.rs`,
//! `descriptor.rs`, `pipeline.rs`) with everything that touches the host cut
//! away: what the title reads back (addresses, sizes, descriptions, slot
//! bytes it copies) stays as the old core gives it.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::Mutex;

use crate::object::{
    self, DESCRIPTOR_HEAP, E_INVALIDARG, HEAP, HRESULT, Iid, Object, PAGEABLE_IIDS, PIPELINE, RESOURCE, S_OK, Table,
    This, guid,
};
use crate::resource::sizes::{self, AllocationInfo, HeapDesc, HeapProperties, Memory, ResourceDesc};

/// The device slots the stand-ins fill. Chained **first** in
/// `device::FUNCTIONS`, so the owning module's own `fill_device` overrides.
pub(crate) const fn fill_device(mut f: [*const (); 160]) -> [*const (); 160] {
    // Pipelines (2.7).
    f[10] = create_pipeline as *const (); // 0x50 graphics
    f[11] = create_pipeline as *const (); // 0x58 compute
    f[62] = create_compute_x as *const (); // 0x1f0
    f[86] = create_pipeline as *const (); // 0x2b0 stream
    // Descriptor heaps and views (2.6).
    f[14] = create_descriptor_heap as *const (); // 0x70
    f[15] = increment_size as *const (); // 0x78
    f[17] = object::ignore as *const (); // 0x88 constant buffer view
    f[18] = object::ignore as *const (); // 0x90 shader resource view
    f[19] = object::ignore as *const (); // 0x98 unordered access view
    f[20] = object::ignore as *const (); // 0xa0 render target view
    f[21] = object::ignore as *const (); // 0xa8 depth view
    f[22] = object::ignore as *const (); // 0xb0 sampler
    f[23] = copy_descriptors as *const (); // 0xb8
    f[24] = copy_descriptors_simple as *const (); // 0xc0
    f[61] = object::ignore as *const (); // 0x1e8 console sampler
    f[70] = object::ignore as *const (); // 0x230 placed shader resource view
    f[71] = object::ignore as *const (); // 0x238 placed unordered access view
    // Resources and heaps (2.5).
    f[25] = sizes::allocation_info as *const (); // 0xc8
    f[26] = custom_heap_properties as *const (); // 0xd0
    f[27] = create_committed as *const (); // 0xd8
    f[28] = create_heap as *const (); // 0xe0
    f[29] = create_placed as *const (); // 0xe8
    f[38] = sizes::copyable_footprints as *const (); // 0x130
    f[76] = create_committed as *const (); // 0x260
    f[108] = sizes::allocation_info2 as *const (); // 0x360
    f[127] = create_committed3 as *const (); // 0x3f8
    f[133] = create_at_address as *const (); // 0x428
    // Page pools (2.4).
    f[74] = register_page_pool as *const (); // 0x250
    f[75] = unregister_page_pool as *const (); // 0x258
    f
}

// ---------------------------------------------------------------- resources

const HEAP_IIDS: [Iid; 4] = [
    guid(0x6b3b2502, 0x6e51, 0x45b3, [0x90, 0xee, 0x98, 0x84, 0x26, 0x5e, 0x8d, 0xf3]),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];
const RESOURCE_IIDS: [Iid; 4] = [
    guid(0x696442be, 0xa72e, 0x4059, [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad]),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
struct Heap {
    object: Object,
    desc: HeapDesc,
    memory: Memory,
}

/// Where a resource's bytes are.
enum Backing {
    Committed(Memory),
    /// In a heap (a reference to it is held).
    Placed { heap: This, offset: u64 },
    /// At an address the title mapped itself.
    Address(*mut u8),
}

#[repr(C)]
struct Resource {
    object: Object,
    desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
}

impl Resource {
    fn data(&self) -> *mut u8 {
        match self.backing {
            Backing::Committed(ref memory) => memory.address() as *mut u8,
            // SAFETY: placement checked the range lies inside the heap.
            Backing::Placed { heap, offset } => unsafe {
                ((*heap.cast::<Heap>()).memory.address() as *mut u8).add(offset as usize)
            },
            Backing::Address(at) => at,
        }
    }
}

impl Drop for Resource {
    fn drop(&mut self) {
        if let Backing::Placed { heap, .. } = self.backing {
            heap_release(heap);
        }
    }
}

fn resource<'a>(this: This) -> &'a Resource {
    // SAFETY: called from resource methods only.
    unsafe { &*this.cast::<Resource>() }
}

fn hand_out_resource(
    desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    let r = Box::new(Resource { object: Object::new(&RESOURCE_FUNCTIONS), desc, heap, heap_flags, backing });
    object::hand_out(RESOURCE, r, iid, &RESOURCE_IIDS, out)
}

extern "system" fn create_committed(
    _: This,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    _state: u32,
    _clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes both descriptions (null is tolerated).
    let (Some(&heap), Some(&desc)) = (unsafe { (heap.as_ref(), desc.as_ref()) }) else {
        return E_INVALIDARG;
    };
    let Some(info) = sizes::footprint(&desc) else {
        tracing::warn!(?desc, "no size for this resource");
        return E_INVALIDARG;
    };
    let memory = match Memory::for_resource(info, heap.kind) {
        Ok(memory) => memory,
        Err(hr) => return hr,
    };
    hand_out_resource(desc, heap, heap_flags, Backing::Committed(memory), iid, out)
}

/// Device method 0x3f8: committed creation with enhanced barriers (the
/// title's back buffers), `(heap, heap flags, desc1, layout, clear,
/// protected session, castable count, castable formats, iid, out)`.
#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn create_committed3(
    this: This,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    _layout: u32,
    clear: *const c_void,
    _protected: This,
    _castable_count: u32,
    _castable: *const u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_committed(this, heap, heap_flags, desc, 0, clear, iid, out)
}

/// Device method 0x428: a resource at an address the title mapped itself,
/// `(address, desc1, layout, clear, iid, out)`.
extern "system" fn create_at_address(
    _: This,
    address: u64,
    desc: *const ResourceDesc,
    _layout: u32,
    _clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if address == 0 {
        return E_INVALIDARG;
    }
    const DEFAULT: HeapProperties =
        HeapProperties { kind: 1, cpu_pages: 0, pool: 0, creation_nodes: 1, visible_nodes: 1 };
    hand_out_resource(desc, DEFAULT, 0, Backing::Address(address as *mut u8), iid, out)
}

extern "system" fn create_heap(_: This, desc: *const HeapDesc, iid: *const Iid, out: *mut This) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let info = AllocationInfo { size: desc.size, alignment: desc.alignment.max(64 << 10) };
    let memory = match Memory::for_resource(info, desc.properties.kind) {
        Ok(memory) => memory,
        Err(hr) => return hr,
    };
    let heap = Box::new(Heap { object: Object::new(&HEAP_FUNCTIONS), desc, memory });
    object::hand_out(HEAP, heap, iid, &HEAP_IIDS, out)
}

extern "system" fn create_placed(
    _: This,
    heap: This,
    offset: u64,
    desc: *const ResourceDesc,
    _state: u32,
    _clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if heap.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: one of our heaps.
    let h = unsafe { &*heap.cast::<Heap>() };
    let fits = sizes::footprint(&desc).is_some_and(|info| {
        offset.is_multiple_of(info.alignment) && offset.checked_add(info.size).is_some_and(|end| end <= h.desc.size)
    });
    if !fits {
        tracing::warn!(?desc, offset, heap = h.desc.size, "placed resource does not fit");
        return E_INVALIDARG;
    }
    object::add_ref(heap);
    hand_out_resource(desc, h.desc.properties, h.desc.flags, Backing::Placed { heap, offset }, iid, out)
}

/// Returns a 20-byte value through a hidden first argument.
pub(crate) extern "system" fn custom_heap_properties(
    out: *mut HeapProperties,
    _: This,
    nodes: u32,
    kind: u32,
) -> *mut HeapProperties {
    const CUSTOM: u32 = 4;
    const NOT_AVAILABLE: u32 = 1;
    const WRITE_BACK: u32 = 3;
    const L0: u32 = 1;
    let nodes = nodes.max(1);
    let cpu_pages = match kind {
        1 => NOT_AVAILABLE,
        2 | 3 => WRITE_BACK,
        _ => 0,
    };
    let properties = HeapProperties {
        kind: CUSTOM,
        cpu_pages,
        pool: if cpu_pages == 0 { 0 } else { L0 },
        creation_nodes: nodes,
        visible_nodes: nodes,
    };
    // SAFETY: the caller passes room for the value.
    if let Some(out) = unsafe { out.as_mut() } {
        *out = properties;
    }
    out
}

extern "system" fn heap_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(HEAP, iid, object::is(iid, &HEAP_IIDS).then_some(this), out)
}
extern "system" fn heap_release(this: This) -> u32 {
    object::release_boxed::<Heap>(this)
}
extern "system" fn heap_desc(this: This, out: *mut HeapDesc) {
    if !out.is_null() {
        // SAFETY: one of our heaps; the title passes room for a description.
        unsafe { out.write((*this.cast::<Heap>()).desc) };
    }
}
extern "system" fn resource_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(RESOURCE, iid, object::is(iid, &RESOURCE_IIDS).then_some(this), out)
}
extern "system" fn resource_release(this: This) -> u32 {
    object::release_boxed::<Resource>(this)
}
extern "system" fn map(this: This, _sub: u32, _read: *const c_void, out: *mut *mut u8) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(resource(this).data()) };
    }
    S_OK
}
extern "system" fn unmap(_: This, _sub: u32, _written: *const c_void) {}
extern "system" fn resource_desc(this: This, out: *mut ResourceDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(resource(this).desc) };
    }
}
extern "system" fn gpu_address(this: This) -> u64 {
    resource(this).data() as u64
}
extern "system" fn heap_properties(this: This, properties: *mut HeapProperties, flags: *mut u32) -> HRESULT {
    let r = resource(this);
    // SAFETY: each out pointer is null or the title's.
    unsafe {
        if let Some(p) = properties.as_mut() {
            *p = r.heap;
        }
        if let Some(f) = flags.as_mut() {
            *f = r.heap_flags;
        }
    }
    S_OK
}

static HEAP_FUNCTIONS: Table<24> = {
    let mut f = crate::families::child::<HEAP, { object::OLD }, 24>();
    f[0] = heap_query as *const ();
    f[2] = heap_release as *const ();
    f[8] = heap_desc as *const (); // 0x40
    Table(f)
};

static RESOURCE_FUNCTIONS: Table<32> = {
    let mut f = crate::families::child::<RESOURCE, { object::OLD }, 32>();
    f[0] = resource_query as *const ();
    f[2] = resource_release as *const ();
    f[8] = map as *const (); // 0x40
    f[9] = unmap as *const (); // 0x48
    f[10] = resource_desc as *const (); // 0x50
    f[11] = gpu_address as *const (); // 0x58
    f[14] = heap_properties as *const (); // 0x70
    Table(f)
};

// ---------------------------------------------------------------- page pools

/// Registered page pools: first address and page count; a handle is an
/// index plus one, a removed pool leaves `None`.
static PAGE_POOLS: Mutex<Vec<Option<(u64, u32)>>> = Mutex::new(Vec::new());

/// Device method 0x250: `(address, page count, handle out)`.
extern "system" fn register_page_pool(_: This, address: u64, pages: u32, out: *mut usize) -> HRESULT {
    if out.is_null() || pages == 0 || !address.is_multiple_of(64 << 10) {
        return E_INVALIDARG;
    }
    let mut pools = PAGE_POOLS.lock().unwrap_or_else(|e| e.into_inner());
    pools.push(Some((address, pages)));
    // SAFETY: checked non-null.
    unsafe { out.write(pools.len()) };
    S_OK
}

/// Device method 0x258.
extern "system" fn unregister_page_pool(_: This, handle: usize) -> HRESULT {
    match PAGE_POOLS.lock().unwrap_or_else(|e| e.into_inner()).get_mut(handle.wrapping_sub(1)) {
        Some(pool @ Some(_)) => {
            *pool = None;
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

// ---------------------------------------------------------------- descriptors

const DESCRIPTOR_HEAP_IIDS: [Iid; 4] = [
    guid(0x8efb471d, 0x616c, 0x4f49, [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51]),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct DescriptorHeapDesc {
    kind: u32,
    count: u32,
    flags: u32,
    nodes: u32,
}

/// Newer titles pass the description followed by memory of their own for
/// the descriptors: an address and its size, or a null address.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Placement {
    address: u64,
    size: u64,
}

#[repr(C)]
struct DescriptorHeap {
    object: Object,
    desc: DescriptorHeapDesc,
    start: u64,
    /// Ours, when the title gave no memory of its own.
    memory: Option<Memory>,
}

/// Bytes per descriptor, by heap type (views, samplers, render targets,
/// depth): the old core's record sizes, which the title copies by.
fn increment(kind: u32) -> Option<u32> {
    [32, 16, 128, 128].get(kind as usize).copied()
}

extern "system" fn increment_size(_: This, kind: u32) -> u32 {
    increment(kind).unwrap_or(0)
}

extern "system" fn create_descriptor_heap(
    _: This,
    desc_ptr: *const DescriptorHeapDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc_ptr.as_ref() }) else {
        return E_INVALIDARG;
    };
    let Some(size) = increment(desc.kind).map(|i| u64::from(i) * u64::from(desc.count.max(1))) else {
        return E_INVALIDARG;
    };
    // SAFETY: read only as a hint, as the old core does: a title passing
    // the plain description has its own stack or data after it.
    let placement = unsafe { desc_ptr.add(1).cast::<Placement>().read_unaligned() };
    // A placement is recognised by its size matching the count (the old
    // core's rule and its shortcut).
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
    let heap = Box::new(DescriptorHeap { object: Object::new(&DESCRIPTOR_HEAP_FUNCTIONS), desc, start, memory });
    object::hand_out(DESCRIPTOR_HEAP, heap, iid, &DESCRIPTOR_HEAP_IIDS, out)
}

fn descriptor_heap<'a>(this: This) -> &'a DescriptorHeap {
    // SAFETY: called from descriptor heap methods only.
    unsafe { &*this.cast::<DescriptorHeap>() }
}

extern "system" fn descriptor_heap_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(DESCRIPTOR_HEAP, iid, object::is(iid, &DESCRIPTOR_HEAP_IIDS).then_some(this), out)
}
extern "system" fn descriptor_heap_release(this: This) -> u32 {
    object::release_boxed::<DescriptorHeap>(this)
}
extern "system" fn descriptor_heap_desc(this: This, out: *mut DescriptorHeapDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(descriptor_heap(this).desc) };
    }
}
/// The same address for the CPU and the GPU start (in a register, as the
/// old core answers).
extern "system" fn descriptor_heap_start(this: This) -> u64 {
    descriptor_heap(this).start
}

static DESCRIPTOR_HEAP_FUNCTIONS: Table<24> = {
    let mut f = crate::families::child::<DESCRIPTOR_HEAP, { object::OLD }, 24>();
    f[0] = descriptor_heap_query as *const ();
    f[2] = descriptor_heap_release as *const ();
    f[8] = descriptor_heap_desc as *const (); // 0x40
    f[9] = descriptor_heap_start as *const (); // 0x48 CPU
    f[10] = descriptor_heap_start as *const (); // 0x50 GPU
    Table(f)
};

/// Device method: `count` descriptors copied as bytes (the title's slots
/// hold the old core's records, which views would write; here nothing
/// does, so the copy carries what the title itself put there).
extern "system" fn copy_descriptors_simple(_: This, count: u32, dst: u64, src: u64, kind: u32) {
    let Some(step) = increment(kind).map(u64::from) else {
        return;
    };
    if dst != 0 && src != 0 {
        // SAFETY: both ranges are descriptor slots the title owns.
        unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, (u64::from(count) * step) as usize) };
    }
}

/// Device method: ranges of descriptors gathered from the sources and
/// scattered to the destinations, in order.
#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn copy_descriptors(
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
    // Each range as (start, count); null sizes mean one descriptor each.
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
            copy_descriptors_simple(std::ptr::null(), n, to, from, kind);
            let bytes = u64::from(n) * u64::from(step);
            (to, from, room, left) = (to + bytes, from + bytes, room - n, left - n);
        }
    }
}

// ---------------------------------------------------------------- pipelines

const PIPELINE_IIDS: [Iid; 4] = [
    guid(0x765a30f3, 0xf624, 0x4c6f, [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45]),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// Graphics, compute and stream creation alike: `(description, iid, out)`.
/// The title gets a pipeline object whose 32-byte packet is zero.
extern "system" fn create_pipeline(_: This, desc: *const u8, iid: *const Iid, out: *mut This) -> HRESULT {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let pipeline = Box::new(crate::families::PipelinePrefix {
        object: Object::new(&PIPELINE_FUNCTIONS),
        packet: [0; 8],
    });
    object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// `CreateComputePipelineStateX(description, extension count, extensions,
/// iid, out)`.
extern "system" fn create_compute_x(
    this: This,
    desc: *const u8,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_pipeline(this, desc, iid, out)
}

extern "system" fn pipeline_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(PIPELINE, iid, object::is(iid, &PIPELINE_IIDS).then_some(this), out)
}
extern "system" fn pipeline_release(this: This) -> u32 {
    object::release_boxed::<crate::families::PipelinePrefix>(this)
}

static PIPELINE_FUNCTIONS: Table<24> = {
    let mut f = crate::families::child::<PIPELINE, { object::OLD }, 24>();
    f[0] = pipeline_query as *const ();
    f[2] = pipeline_release as *const ();
    Table(f)
};

// ---------------------------------------------------------------- upload memory

/// Bytes of the arena `AllocateUploadX` hands out of.
const UPLOAD_ARENA: usize = 64 << 20;

/// `AllocateUploadX`: `bytes` at `align` from one arena that wraps. The title
/// writes ~11 KB a frame here (digest section 7), so the arena wraps after
/// thousands of frames; lists execute nothing yet, so nothing reads it.
pub(crate) fn upload(bytes: u64, align: u64) -> *mut u8 {
    struct Arena {
        base: usize,
        next: usize,
    }
    // SAFETY: the base is only an address.
    unsafe impl Send for Arena {}
    static ARENA: Mutex<Option<Arena>> = Mutex::new(None);
    let align = align.max(16).next_power_of_two() as usize;
    let bytes = bytes as usize;
    if bytes == 0 || bytes > UPLOAD_ARENA / 4 {
        return std::ptr::null_mut();
    }
    let mut arena = ARENA.lock().unwrap_or_else(|e| e.into_inner());
    let a = arena.get_or_insert_with(|| {
        // Never freed: upload memory lives for the process.
        let memory = Box::leak(vec![0u8; UPLOAD_ARENA + 65536].into_boxed_slice());
        Arena { base: (memory.as_mut_ptr() as usize).next_multiple_of(65536), next: 0 }
    });
    let mut at = (a.base + a.next).next_multiple_of(align);
    if at + bytes > a.base + UPLOAD_ARENA {
        at = a.base;
    }
    a.next = at + bytes - a.base;
    at as *mut u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    #[test]
    fn resources_at_an_address_answer_it() {
        let desc = ResourceDesc {
            dimension: 1,
            alignment: 0,
            width: 0x1000,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 0,
            sample_count: 1,
            sample_quality: 0,
            layout: 1,
            flags: 0,
        };
        let mut r = std::ptr::null();
        let hr = create_at_address(std::ptr::null(), 0x7000_0000, &desc, 0, std::ptr::null(), &RESOURCE_IIDS[0], &mut r);
        assert_eq!(hr, S_OK);
        assert_eq!(slot::<extern "system" fn(This) -> u64>(r, 0x58)(r), 0x7000_0000);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(r, 0x10)(r), 0);
    }

    #[test]
    fn descriptor_copies_gather_and_scatter() {
        let src: Vec<u8> = (0..96).collect();
        let mut dst = vec![0u8; 96];
        let s = [src.as_ptr() as u64];
        let d = [dst.as_mut_ptr() as u64, dst.as_mut_ptr() as u64 + 64];
        let (dn, sn) = ([2u32, 1], [3u32]);
        copy_descriptors(std::ptr::null(), 2, d.as_ptr(), dn.as_ptr(), 1, s.as_ptr(), sn.as_ptr(), 0);
        assert_eq!(dst, src);
    }

    #[test]
    fn uploads_are_aligned_and_wrap() {
        let a = upload(100, 256) as usize;
        let b = upload(100, 256) as usize;
        assert!(a.is_multiple_of(256) && b.is_multiple_of(256) && b > a);
        assert!(upload(0, 16).is_null());
    }
}
