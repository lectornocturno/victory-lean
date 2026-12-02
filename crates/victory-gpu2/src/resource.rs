//! Heaps, placed and committed resources (session 2.5, with [`crate::texture`]).
//!
//! Design (`docs/PHASE2-PLAN.md` section 2): a resource is a title object
//! plus its description, made once at creation. Buffers live in title memory
//! and are seen on the card through the mirror (`memory::locate`); their
//! mirror tiles are bound at creation on the bind worker
//! (`memory::bind_soon`). Textures the card writes (render target, depth,
//! unordered access) get their host copy at creation; textures the title
//! fills get theirs when something first asks for it (a view, 2.6;
//! `texture::at`). Host objects are made at creation or at a view's making,
//! never per draw (`budget::Counter::PerDrawObjects`).
//!
//! **Owns** the heap and resource tables ([`HEAP`], [`RESOURCE`]) and the
//! device slots of [`fill_device`] (2.4 writes the page pool slots, in
//! `memory::fill_device`). The pure sizes (descriptions, console layouts,
//! footprints, allocation info, resource memory) are in [`sizes`], forked
//! from the old core in 2.3.
//!
//! What it hands out: [`ResourceRef`] and [`describe`] (descriptors 2.6 make
//! views and keep objects alive per slot from it; lists 2.8 name resources
//! by it), `texture::of_resource` for a texture's host copy, and the title's
//! allocator and page mappers the runtime gives the device (outward:
//! `victory-hle` calls the `use_*` functions before device creation).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub(crate) mod sizes;

use std::ffi::c_void;
use std::sync::OnceLock;

use crate::families::child;
use crate::object::{
    self, E_INVALIDARG, HEAP as K_HEAP, HRESULT, Iid, OLD, Object, PAGEABLE_IIDS, RESOURCE as K_RESOURCE, S_OK, Table,
    This, guid,
};
use sizes::{AllocationInfo, BUFFER, HeapDesc, HeapProperties, Memory, ResourceDesc};

/// The heap table.
pub(crate) static HEAP: Table<24> = {
    let mut f = child::<K_HEAP, OLD, 24>();
    f[0] = heap_query as *const ();
    f[2] = heap_release as *const ();
    f[8] = heap_desc as *const (); // 0x40
    Table(f)
};

/// The resource table. Slot 11 (`GetGPUVirtualAddress`) returns a value:
/// written, never a stand-in.
pub(crate) static RESOURCE: Table<32> = {
    let mut f = child::<K_RESOURCE, OLD, 32>();
    f[0] = resource_query as *const ();
    f[2] = resource_release as *const ();
    f[8] = map as *const (); // 0x40
    f[9] = unmap as *const (); // 0x48
    f[10] = resource_desc as *const (); // 0x50
    f[11] = gpu_address as *const (); // 0x58
    f[14] = heap_properties as *const (); // 0x70
    Table(f)
};

/// The resource device slots: 25-29, 38, 76, 108, 127, 133 (allocation info,
/// custom heap properties, committed, heaps, placed, footprints, at an
/// address).
pub(crate) const fn fill_device(mut f: [*const (); 160]) -> [*const (); 160] {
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
    f
}

/// What the others need to know of a resource, made once at its creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Described {
    pub kind: ResourceKind,
    /// The host's resource description fields the others read: format
    /// (DXGI), width, height, depth or array size, mip levels, flags (the
    /// title's).
    pub format: u32,
    pub width: u64,
    pub height: u32,
    pub depth_or_array: u16,
    pub mips: u16,
    pub flags: u32,
    /// Where its bytes are in title memory (a texture's too).
    pub address: u64,
    /// The host texture of a texture the card writes, once something has
    /// asked for it (C2: made at first use, `texture::of_resource`), or none:
    /// not asked for yet, a buffer (it lives in the mirror), or a texture the
    /// title fills (its host copy is made when asked for too).
    pub host: Option<HostResource>,
}

/// A host texture (its serial; `texture::by_serial` resolves it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HostResource(pub u32);

/// What `resource` is (`None`: not a resource of ours).
pub fn describe(resource: ResourceRef) -> Option<Described> {
    let r = of(resource)?;
    let d = &r.desc;
    Some(Described {
        kind: if d.dimension == BUFFER {
            ResourceKind::Buffer { address: r.data() as u64, len: d.width }
        } else {
            ResourceKind::Texture
        },
        format: d.format,
        width: d.width,
        height: d.height,
        depth_or_array: d.depth_or_array_size,
        mips: d.mip_levels,
        flags: d.flags,
        address: r.data() as u64,
        #[cfg(windows)]
        host: r.host.get().and_then(|h| h.as_ref()).map(|h| HostResource(h.serial)),
        #[cfg(not(windows))]
        host: None,
    })
}

/// A title resource object (its address).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResourceRef(pub usize);

/// What a resource is, as the others need to know it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    /// A buffer at a title address.
    Buffer { address: u64, len: u64 },
    /// A texture (its card copy is `texture`'s).
    Texture,
}

// ---------------------------------------------------------------- heaps and resources

const HEAP_IIDS: [Iid; 4] = [
    guid(0x6b3b2502, 0x6e51, 0x45b3, [0x90, 0xee, 0x98, 0x84, 0x26, 0x5e, 0x8d, 0xf3]),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];
pub(crate) const RESOURCE_IIDS: [Iid; 4] = [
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
pub(crate) struct Resource {
    object: Object,
    pub(crate) desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
    /// The host copy of a texture the card writes, made at its first use
    /// (Wave C, C2): the first `texture::of_resource` for it, which a view's
    /// making, a list's translation or a present already calls (the lookup
    /// was there before; nothing new is tracked per draw). Before C2 it was
    /// made at creation, and the house held 3.45 GB of them against the old
    /// core's 1.9 (digest 35). Held here while the title holds the resource;
    /// lists and slots that name it hold it past that.
    #[cfg(windows)]
    pub(crate) host: std::sync::OnceLock<Option<std::sync::Arc<crate::texture::HostTexture>>>,
    /// What a texture the card writes is made with at its first use: the
    /// title's state and clear value at creation. None: a buffer, or a
    /// texture the title fills.
    #[cfg(windows)]
    pub(crate) written: Option<(u32, Option<[u32; 5]>)>,
}

impl Resource {
    pub(crate) fn data(&self) -> *mut u8 {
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
        // Records naming it go stale (2.6: a view of a released resource is
        // never looked up again; the diff worker holds the object while it
        // makes a slot, `descriptor::record::view_held`).
        crate::descriptor::forget(std::ptr::from_ref(self) as usize);
        // (C6: a castable view's written texture is no longer there.)
        crate::cast::forget(std::ptr::from_ref(self) as usize, self.data() as u64, &self.desc);
        #[cfg(windows)]
        if self.desc.dimension == BUFFER {
            crate::memory::address::buffer_gone(std::ptr::from_ref(self) as usize, self.data() as u64);
        }
        // (C5: a water read back of it no longer lands.)
        #[cfg(windows)]
        crate::texback::released(std::ptr::from_ref(self) as usize);
        if let Backing::Placed { heap, .. } = self.backing {
            heap_release(heap);
        }
    }
}

fn resource<'a>(this: This) -> &'a Resource {
    // SAFETY: called from resource methods only.
    unsafe { &*this.cast::<Resource>() }
}

/// The resource behind `r`, if it is one of ours (its table is ours).
pub(crate) fn of<'a>(r: ResourceRef) -> Option<&'a Resource> {
    if r.0 == 0 || r.0 % 8 != 0 {
        return None;
    }
    // Its first word is its table, read without faulting (a pointer that is
    // not a resource reads as something else, or as zeros).
    #[cfg(windows)]
    let table = {
        let mut w = [0u8; 8];
        crate::memory::read_title(r.0 as u64, &mut w);
        usize::from_ne_bytes(w)
    };
    // SAFETY: (tests) the caller's pointer is readable.
    #[cfg(not(windows))]
    let table = unsafe { *(r.0 as *const usize) };
    (table == RESOURCE.0.as_ptr() as usize).then(|| resource(r.0 as This))
}

#[allow(clippy::too_many_arguments)]
fn hand_out_resource(
    desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
    state: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    let r = Box::new(Resource {
        object: Object::new(&RESOURCE),
        desc,
        heap,
        heap_flags,
        backing,
        #[cfg(windows)]
        host: std::sync::OnceLock::new(),
        #[cfg(windows)]
        written: (desc.dimension != BUFFER && !crate::texture::desc::fills(&desc)).then(|| {
            // SAFETY: the title passes a whole clear value or null.
            (state, (!clear.is_null()).then(|| unsafe { clear.cast::<[u32; 5]>().read_unaligned() }))
        }),
    });
    let at = r.data() as u64;
    // (C6: written textures a view placed in their memory may read cast.)
    crate::cast::note(std::ptr::from_ref(&*r) as usize, at, &desc);
    // (C5: water-kind textures, counted.)
    crate::texture::desc::note_water(&desc, sizes::footprint(&desc).map_or(0, |i| i.size));
    // (C5: a resource made over a water texture's memory: its read backs stop.)
    #[cfg(windows)]
    crate::texback::replaced(at, sizes::footprint(&desc).map_or(0, |i| i.size));
    #[cfg(not(windows))]
    let _ = (state, clear);
    if desc.dimension == BUFFER {
        crate::memory::bind_soon(at, desc.width);
        // (M3: title memory by address knows the title's buffers.)
        #[cfg(windows)]
        crate::memory::address::buffer_made(std::ptr::from_ref(&*r) as usize, at, desc.width);
    }
    object::hand_out(K_RESOURCE, r, iid, &RESOURCE_IIDS, out)
}

extern "system" fn create_committed(
    _: This,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    state: u32,
    clear: *const c_void,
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
    hand_out_resource(desc, heap, heap_flags, Backing::Committed(memory), state, clear, iid, out)
}

/// Device method 0x3f8: committed creation with enhanced barriers (the
/// title's back buffers), `(heap, heap flags, desc1, layout, clear,
/// protected session, castable count, castable formats, iid, out)`. The
/// layout is taken as the common state.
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
    clear: *const c_void,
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
    const DEFAULT: HeapProperties = HeapProperties { kind: 1, cpu_pages: 0, pool: 0, creation_nodes: 1, visible_nodes: 1 };
    hand_out_resource(desc, DEFAULT, 0, Backing::Address(address as *mut u8), 0, clear, iid, out)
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
    let heap = Box::new(Heap { object: Object::new(&HEAP), desc, memory });
    object::hand_out(K_HEAP, heap, iid, &HEAP_IIDS, out)
}

#[allow(clippy::too_many_arguments)]
extern "system" fn create_placed(
    _: This,
    heap: This,
    offset: u64,
    desc: *const ResourceDesc,
    state: u32,
    clear: *const c_void,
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
    hand_out_resource(desc, h.desc.properties, h.desc.flags, Backing::Placed { heap, offset }, state, clear, iid, out)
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
    object::answer(K_HEAP, iid, object::is(iid, &HEAP_IIDS).then_some(this), out)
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
    object::answer(K_RESOURCE, iid, object::is(iid, &RESOURCE_IIDS).then_some(this), out)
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

/// For the harness and the bench: creation as the title's device would do
/// it (the device's own slots are reached through its table, which needs a
/// title device).
pub mod make {
    use super::*;

    /// A committed resource: `(heap kind, description words, state, clear)`;
    /// the title object's address. `desc` is 56 bytes in the D3D12 layout.
    pub fn committed(heap_kind: u32, desc: &[u32; 14], state: u32, clear: Option<[u32; 5]>) -> Option<ResourceRef> {
        let heap = HeapProperties { kind: heap_kind, cpu_pages: 0, pool: 0, creation_nodes: 1, visible_nodes: 1 };
        let d = crate::texture::desc::from_words(desc);
        let c = clear.as_ref().map_or(std::ptr::null(), |c| std::ptr::from_ref(c).cast());
        let mut out = std::ptr::null();
        (create_committed(std::ptr::null(), &heap, 0, &d, state, c, &RESOURCE_IIDS[0], &mut out) == S_OK)
            .then_some(ResourceRef(out as usize))
    }

    /// A resource at an address the caller mapped.
    pub fn at_address(address: u64, desc: &[u32; 14]) -> Option<ResourceRef> {
        let d = crate::texture::desc::from_words(desc);
        let mut out = std::ptr::null();
        (create_at_address(std::ptr::null(), address, &d, 0, std::ptr::null(), &RESOURCE_IIDS[0], &mut out) == S_OK)
            .then_some(ResourceRef(out as usize))
    }

    /// Releases one reference to a resource made here.
    pub fn release(r: ResourceRef) -> u32 {
        resource_release(r.0 as This)
    }
}

pub type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;
pub type FreeRoutine = extern "system" fn(*mut c_void, u64);
static ALLOCATOR: OnceLock<(AllocRoutine, FreeRoutine)> = OnceLock::new();

/// Committed resources get their memory from the title's general allocator,
/// as on the console. The runtime names it before the device exists.
pub fn use_allocator(alloc: AllocRoutine, free: FreeRoutine) {
    let _ = ALLOCATOR.set((alloc, free));
}

/// The title's allocator, if the runtime gave one.
#[allow(dead_code)]
pub(crate) fn allocator() -> Option<(AllocRoutine, FreeRoutine)> {
    ALLOCATOR.get().copied()
}

/// Maps the physical pages behind one range of title memory at another,
/// `(to, from, len)` (`from` 0 unmaps); false on failure.
pub type PageMapper = fn(u64, u64, u64) -> bool;
static PAGE_MAPPER: OnceLock<PageMapper> = OnceLock::new();

/// The runtime's page mapper, for the queues' page-mapping copies.
pub fn use_page_mapper(mapper: PageMapper) {
    let _ = PAGE_MAPPER.set(mapper);
}

/// As a [`PageMapper`], many at once: `(to, from, len)` each, in order.
pub type ManyPageMapper = fn(&[(u64, u64, u64)]) -> bool;
static MANY_PAGE_MAPPER: OnceLock<ManyPageMapper> = OnceLock::new();

/// The runtime's mapper of many pages at once.
pub fn use_many_page_mapper(mapper: ManyPageMapper) {
    let _ = MANY_PAGE_MAPPER.set(mapper);
}

/// The runtime's mappers, for the line's `CopyPageMappingsBatchX` (2.3/2.11).
#[allow(dead_code)]
pub(crate) fn page_mappers() -> (Option<PageMapper>, Option<ManyPageMapper>) {
    (PAGE_MAPPER.get().copied(), MANY_PAGE_MAPPER.get().copied())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    fn buffer(width: u64) -> ResourceDesc {
        ResourceDesc {
            dimension: 1,
            alignment: 0,
            width,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 0,
            sample_count: 1,
            sample_quality: 0,
            layout: 1,
            flags: 0,
        }
    }

    #[test]
    fn resources_at_an_address_answer_it() {
        let desc = buffer(0x1000);
        let mut r = std::ptr::null();
        let hr = create_at_address(std::ptr::null(), 0x7000_0000, &desc, 0, std::ptr::null(), &RESOURCE_IIDS[0], &mut r);
        assert_eq!(hr, S_OK);
        assert_eq!(slot::<extern "system" fn(This) -> u64>(r, 0x58)(r), 0x7000_0000);
        let d = describe(ResourceRef(r as usize)).unwrap();
        assert_eq!(d.kind, ResourceKind::Buffer { address: 0x7000_0000, len: 0x1000 });
        assert_eq!(d.host, None);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(r, 0x10)(r), 0);
    }

    #[test]
    fn describe_refuses_what_is_not_a_resource() {
        let not = [0usize; 8];
        assert!(describe(ResourceRef(not.as_ptr() as usize)).is_none());
        assert!(describe(ResourceRef(0)).is_none());
    }

    #[test]
    fn placed_resources_hold_their_heap_and_must_fit() {
        let hd = HeapDesc {
            size: 1 << 20,
            properties: HeapProperties { kind: 1, cpu_pages: 0, pool: 0, creation_nodes: 1, visible_nodes: 1 },
            alignment: 0,
            flags: 0,
        };
        let mut heap = std::ptr::null();
        assert_eq!(create_heap(std::ptr::null(), &hd, &HEAP_IIDS[0], &mut heap), S_OK);
        let mut r = std::ptr::null();
        let d = buffer(0x10000);
        assert_eq!(create_placed(std::ptr::null(), heap, 0x10000, &d, 0, std::ptr::null(), &RESOURCE_IIDS[0], &mut r), S_OK);
        let at = slot::<extern "system" fn(This) -> u64>(r, 0x58)(r);
        // SAFETY: our heap.
        assert_eq!(at, unsafe { (*heap.cast::<Heap>()).memory.address() } + 0x10000);
        let mut bad = std::ptr::null();
        let past = create_placed(std::ptr::null(), heap, 1 << 20, &d, 0, std::ptr::null(), &RESOURCE_IIDS[0], &mut bad);
        assert_eq!(past, E_INVALIDARG);
        assert_eq!(resource_release(r), 0);
        assert_eq!(heap_release(heap), 0);
    }
}
