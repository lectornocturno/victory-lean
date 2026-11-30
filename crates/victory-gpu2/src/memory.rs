//! Title memory (session 2.4, "memory spine"): the `title_memory_*`
//! notifications from the OS layer, the address directory, the card-resident
//! mirror, physical dirty tracking with aliases, the harvest, the upload
//! ring and sync list, the "last sent" diff of card-written pages, card-side
//! buffer copies, upload arenas and the readback list.
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Memory"; mirror shape from
//! session 2.1's decision in the digest):
//! - The mirror is keyed by title address and **bound once, never rebound**:
//!   a remap marks pages dirty, it does not move the mirror. Aliases of one
//!   physical page are separate tiles; dirtiness is tracked physically, as
//!   the old core's `watch.rs` does.
//! - Dirty pages are harvested **once per batch** by workers into an upload
//!   ring; a sync list copies them up before the batch on the same queue.
//!   The harvest is the line's **last gate** ([`crate::line::Gate::Harvest`]).
//! - Pages the card writes keep a "last sent" copy, so only changed byte runs
//!   go up. Shader writes are copied back **only** for the readback list
//!   ([`Readback`]); any other copy-back counts `budget::Counter::CopybackBytes`.
//!
//! What it hands out (other sessions build on these; change them only with
//! the sessions that use them):
//! - [`locate`]: title address range → [`MirrorRange`] (lists 2.8 for vertex,
//!   index and root views; descriptors 2.6 for buffer views; resources 2.5).
//! - [`harvest`] → [`Harvest`] (the line 2.3 gates on it; textures 2.5 take
//!   the runs that fall in live texture memory as their upload trigger).
//! - [`Readback`] entries (the line's landing 2.3 runs them after the fence).
//! - [`allocate_upload`]: `AllocateUploadX` memory (lists 2.8).
//!
//! Budget line: `PageCopyBytes`, `PageCopyNs` (harvest and sync list),
//! `CopybackBytes` (invariant, must stay 0).
//!
//! Today: the notifications are accepted and dropped (nothing is mirrored
//! yet), but the remap/read exclusion is real, since the OS layer relies on
//! it (`title_memory_remapping` against `title_memory_reading`).

use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The page size dirtiness is tracked in by the kernel (4 KiB) and the tile
/// the mirror and the harvest work in (64 KiB, as `watch.rs` folds them).
pub const PAGE: u64 = 4096;
pub const TILE: u64 = 65536;

/// A run of dirty tiles: the first tile's title address and how many.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRun {
    pub address: u64,
    pub tiles: u32,
}

/// Which of the mirror's host buffers (opaque; 2.4 resolves it to the host
/// resource when it records copies and views).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MirrorBuffer(pub u32);

/// Where a title address range lives on the card: a range of one mirror
/// buffer. A title range never spans two (the directory splits at buffer
/// edges; a caller that gets `None` for a range asks for its parts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MirrorRange {
    pub buffer: MirrorBuffer,
    pub offset: u64,
    pub len: u64,
}

/// One batch's harvest: the dirty runs copied up by the sync list before
/// the batch, its bytes, and the harvest's number (the line's gate waits
/// for it).
#[derive(Clone, Debug, Default)]
pub struct Harvest {
    pub epoch: u64,
    pub runs: Vec<PageRun>,
    pub bytes: u64,
}

/// What the title's CPU reads back of the card's writes: the only copy-back
/// there is (frame tokens, query results, timestamps, readback buffers such
/// as the water maps). Known list, checked at start-up (2.2's read trap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadbackKind {
    FrameToken,
    QueryResult,
    Timestamp,
    Buffer,
}

/// An entry of the readback list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Readback {
    pub address: u64,
    pub len: u64,
    pub kind: ReadbackKind,
}

/// The mirror range of `[address, address + len)`. shortcut: no mirror yet
/// (2.4).
pub fn locate(address: u64, len: u64) -> Option<MirrorRange> {
    let _ = (address, len);
    None
}

/// The dirty tiles since the last harvest, copied into the upload ring.
/// shortcut: nothing is tracked yet (2.4); an empty harvest.
pub fn harvest() -> Harvest {
    Harvest::default()
}

/// `AllocateUploadX` memory: `bytes` at `align`, outside title reservations
/// and inside [4 GiB, 2^37) (translated shaders address 40 bits). shortcut:
/// none yet (2.4).
pub fn allocate_upload(bytes: u64, align: u64) -> Option<u64> {
    let _ = (bytes, align);
    None
}

/// Title memory's mapping lock: remaps take it to write, readers that must
/// not see a remap half done take it to read.
static MAPPING: RwLock<()> = RwLock::new(());

/// Held while the OS layer changes title mappings ([`title_memory_remapping`]).
pub struct Remapping(#[allow(dead_code)] RwLockWriteGuard<'static, ()>);
/// Held while reading title memory that must not be remapped meanwhile
/// ([`title_memory_reading`]).
pub struct Reading(#[allow(dead_code)] RwLockReadGuard<'static, ()>);
/// Held while the kernel writes title memory for the title (file reads).
pub struct KernelWrite(#[allow(dead_code)] usize, #[allow(dead_code)] usize);

/// The OS layer is about to change title mappings: until the guard drops.
pub fn title_memory_remapping() -> Remapping {
    Remapping(MAPPING.write().unwrap_or_else(|e| e.into_inner()))
}

/// Holds remaps off while the caller reads title memory.
pub fn title_memory_reading() -> Reading {
    Reading(MAPPING.read().unwrap_or_else(|e| e.into_inner()))
}

/// The title allocated graphics memory. shortcut: dropped until 2.4.
pub fn title_memory_allocated(at: usize, len: usize) {
    let _ = (at, len);
}

/// The title freed graphics memory. shortcut: dropped until 2.4.
pub fn title_memory_freed(at: usize, len: usize) {
    let _ = (at, len);
}

/// The title is about to free memory. shortcut: dropped until 2.4.
pub fn title_memory_freeing(at: usize, len: usize) {
    let _ = (at, len);
}

/// Pages were remapped (now show other memory). shortcut: dropped until 2.4.
pub fn title_memory_remapped(at: usize, len: usize) {
    let _ = (at, len);
}

/// Pages are about to be unmapped. shortcut: dropped until 2.4.
pub fn title_memory_unmapping(at: usize, len: usize) {
    let _ = (at, len);
}

/// A placeholder is about to be split. shortcut: dropped until 2.4.
pub fn title_memory_splitting(at: usize, len: usize) {
    let _ = (at, len);
}

/// A section (physical memory the title maps at several addresses) was
/// made. shortcut: dropped until 2.4.
pub fn title_memory_section(section: usize, bytes: u64, committed: bool) {
    let _ = (section, bytes, committed);
}

/// A section is gone. shortcut: dropped until 2.4.
pub fn title_memory_section_gone(section: usize) {
    let _ = section;
}

/// A view of a section was mapped at `at`. shortcut: dropped until 2.4.
pub fn title_memory_view(at: usize, len: usize, section: usize, offset: u64) {
    let _ = (at, len, section, offset);
}

/// Title memory was written by a path write watching does not see.
/// shortcut: dropped until 2.4.
pub fn title_memory_written(at: usize, len: usize, pages: bool) {
    let _ = (at, len, pages);
}

/// The kernel is about to write title memory for the title: until the
/// guard drops. shortcut: nothing is guarded until 2.4.
pub fn kernel_writing(at: usize, len: usize) -> KernelWrite {
    KernelWrite(at, len)
}

/// The kernel will write title memory (no guard). shortcut: dropped until 2.4.
pub fn writing(at: usize, len: usize) {
    let _ = (at, len);
}
