//! Heaps, placed and committed resources (session 2.5, with [`crate::texture`]).
//!
//! Design (`docs/PHASE2-PLAN.md` section 2): buffers live in title memory and
//! are seen on the card through the mirror (`memory::locate`); a resource is
//! a title object plus its description, made once at creation. Host objects
//! are made at creation, never per draw (`budget::Counter::PerDrawObjects`).
//! Forked parts to come: formats, footprints, detile and staging
//! (`victory-gpu/src/resource.rs:1-900`).
//!
//! What it hands out: [`ResourceRef`] (descriptors 2.6 and lists 2.8 name
//! resources by it), and the title's allocator and page mappers the runtime
//! gives the device (outward: `victory-hle` calls the `use_*` functions
//! before device creation).

use std::ffi::c_void;
use std::sync::OnceLock;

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
