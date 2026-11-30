//! Heaps, placed and committed resources (session 2.5, with [`crate::texture`]).
//!
//! Design (`docs/PHASE2-PLAN.md` section 2): buffers live in title memory and
//! are seen on the card through the mirror (`memory::locate`); a resource is
//! a title object plus its description, made once at creation. Host objects
//! are made at creation, never per draw (`budget::Counter::PerDrawObjects`).
//! Forked parts to come: formats, footprints, detile and staging
//! (`victory-gpu/src/resource.rs:1-900`).
//!
//! **Owns** the heap and resource tables ([`HEAP`], [`RESOURCE`]) and the
//! device slots of [`fill_device`] (2.4 writes the page pool slots, in
//! `memory::fill_device`).
//!
//! What it hands out: [`ResourceRef`] and [`describe`] (descriptors 2.6 make
//! views and keep objects alive per slot from it; lists 2.8 name resources
//! by it), and the title's allocator and page mappers the runtime gives the
//! device (outward: `victory-hle` calls the `use_*` functions before device
//! creation).

pub(crate) mod sizes;

use std::ffi::c_void;
use std::sync::OnceLock;

use crate::families::child;
use crate::object::{HEAP as K_HEAP, OLD, RESOURCE as K_RESOURCE, Table};

/// The heap table (2.5).
pub(crate) static HEAP: Table<24> = Table(child::<K_HEAP, OLD, 24>());
/// The resource table (2.5). Fill slot 11 (`GetGPUVirtualAddress`) before
/// handing out a resource: it returns a value, and a stand-in would answer
/// `E_NOTIMPL` as one.
pub(crate) static RESOURCE: Table<32> = Table(child::<K_RESOURCE, OLD, 32>());

/// The resource device slots: 25-29, 38, 76, 108, 127, 133 (allocation info,
/// committed, heaps, placed, footprints, at an address). Today none.
pub(crate) const fn fill_device(f: [*const (); 160]) -> [*const (); 160] {
    f
}

/// What the others need to know of a resource, made once at its creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Described {
    pub kind: ResourceKind,
    /// The host's resource description fields the others read: format
    /// (DXGI), width, height, depth or array size, mip levels, flags.
    pub format: u32,
    pub width: u64,
    pub height: u32,
    pub depth_or_array: u16,
    pub mips: u16,
    pub flags: u32,
    /// The host resource behind it (opaque; 2.5's), or none for a buffer
    /// that lives only in the mirror.
    pub host: Option<HostResource>,
}

/// A host resource (opaque handle; 2.5 resolves it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HostResource(pub u32);

/// What `resource` is. shortcut: no resources yet (2.5).
pub fn describe(resource: ResourceRef) -> Option<Described> {
    let _ = resource;
    None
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
