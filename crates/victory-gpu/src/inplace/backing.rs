//! The platform's part of title memory in place: where the title's pages
//! are views of sections, what the host says of an address, and showing a
//! section's pages again at an address of ours (a mirror) so that a heap
//! can be opened there.
//!
//! The card's driver takes a range of host memory only if every page of it
//! is present and writable when the heap is opened; a driver that cannot
//! take it may hand out other memory without a word (vkd3d-proton does:
//! `vkd3d_import_host_memory` falls back to a fresh allocation and reports
//! success). A mirror meets the rule by construction: every page is mapped
//! by us, read-write, and nothing else changes it. Whether the host really
//! gave the card those pages is checked on each slab it opens
//! (`place::verify`).
//!
//! What is generic lives in `inplace`; what a platform gives is [`Backing`]:
//! - Linux (Wine, native remap on): the native helper maps the section's
//!   unix file at our address (`crate::native::map_mirror`), in a
//!   reservation made through Wine, which keeps seeing its reservation
//!   there.
//! - Windows: none yet ([`NoBacking`]: view memory is always copied). A real
//!   one would map views of the title's sections into a placeholder of ours
//!   (`MapViewOfFile3` with `MEM_REPLACE_PLACEHOLDER`); the Direct3D runtime
//!   opens a view of a section only if the section is made with
//!   `SEC_COMMIT` (the page pool is made with `SEC_RESERVE` today, see the
//!   top of `inplace`), so that change comes first.

use std::ffi::c_void;

use windows_sys::Win32::System::Memory::{self as mem, MEMORY_BASIC_INFORMATION};

/// `bytes` of section `section` (its handle) from `offset`: one stretch of
/// a mirror.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Piece {
    pub(crate) section: usize,
    pub(crate) offset: u64,
    pub(crate) bytes: usize,
}

/// Why a mirror was not made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoMirror {
    /// The platform has no way (or native remapping is off).
    Unsupported,
    /// A section's file could not be had.
    NoFile,
    /// No address of ours, or a map refused.
    Refused,
}

/// A mirror, released when dropped. Whoever opened a heap on it keeps it
/// until the heap is gone.
pub(crate) struct Mirror {
    pub(crate) base: usize,
    pub(crate) len: usize,
    release: fn(usize, usize),
}

impl Drop for Mirror {
    fn drop(&mut self) {
        (self.release)(self.base, self.len);
    }
}

/// A platform's way to find and mirror title view memory.
pub(crate) trait Backing: Sync {
    /// Whether mirrors can be made at all.
    fn supported(&self) -> bool;
    /// Whether `[at, at + len)` lies where the title maps views of its
    /// sections (pages there are view memory even where nothing is mapped).
    fn in_pool(&self, at: usize, len: usize) -> bool;
    /// What the host says of the memory at `at`.
    fn query(&self, at: usize) -> Option<MEMORY_BASIC_INFORMATION>;
    /// Shows `pieces` one after another from a fresh address of ours,
    /// read-write; every piece a whole number of 64 KiB pages.
    fn mirror(&self, pieces: &[Piece]) -> Result<Mirror, NoMirror>;
    /// The section `section` is gone (its handle may be given out again):
    /// what the backing kept of it goes.
    fn section_gone(&self, section: usize);
}

/// The platform's backing.
pub(crate) fn backing() -> &'static dyn Backing {
    if crate::native::on() { &LinuxBacking } else { &NoBacking }
}

fn host_query(at: usize, query: unsafe fn(*const c_void, *mut MEMORY_BASIC_INFORMATION, usize) -> usize) -> Option<MEMORY_BASIC_INFORMATION> {
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { query(at as *const c_void, &mut info, size_of_val(&info)) };
    (n != 0).then_some(info)
}

/// No mirrors: view memory is copied.
pub(crate) struct NoBacking;

impl Backing for NoBacking {
    fn supported(&self) -> bool {
        false
    }
    fn in_pool(&self, _: usize, _: usize) -> bool {
        false
    }
    fn query(&self, at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
        unsafe fn q(a: *const c_void, i: *mut MEMORY_BASIC_INFORMATION, n: usize) -> usize {
            // SAFETY: the caller's pointer and size.
            unsafe { mem::VirtualQuery(a, i, n) }
        }
        host_query(at, q)
    }
    fn mirror(&self, _: &[Piece]) -> Result<Mirror, NoMirror> {
        Err(NoMirror::Unsupported)
    }
    fn section_gone(&self, _: usize) {}
}

/// Linux under Wine, through the native helper.
pub(crate) struct LinuxBacking;

fn linux_release(base: usize, len: usize) {
    crate::native::unmap_mirror(base, len);
    // SAFETY: our reservation, inaccessible again.
    unsafe { mem::VirtualFree(base as *mut c_void, 0, mem::MEM_RELEASE) };
}

impl Backing for LinuxBacking {
    fn supported(&self) -> bool {
        true
    }
    fn in_pool(&self, at: usize, len: usize) -> bool {
        crate::native::in_pool(at, len)
    }
    fn query(&self, at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
        unsafe fn q(a: *const c_void, i: *mut MEMORY_BASIC_INFORMATION, n: usize) -> usize {
            // SAFETY: the caller's pointer and size.
            unsafe { crate::native::VirtualQuery(a, i, n) }
        }
        host_query(at, q)
    }
    fn mirror(&self, pieces: &[Piece]) -> Result<Mirror, NoMirror> {
        const K64: usize = 64 << 10;
        let len: usize = pieces.iter().map(|p| p.bytes).sum();
        if len == 0 || pieces.iter().any(|p| !p.bytes.is_multiple_of(K64)) {
            return Err(NoMirror::Refused);
        }
        // The files first: nothing is reserved for an ask that cannot be met.
        let files = pieces.iter().map(|p| crate::native::file_of(p.section).ok_or(NoMirror::NoFile)).collect::<Result<Vec<i64>, _>>()?;
        // SAFETY: a reservation of our own.
        let base = unsafe { mem::VirtualAlloc(std::ptr::null(), len, mem::MEM_RESERVE, mem::PAGE_NOACCESS) } as usize;
        if base == 0 {
            return Err(NoMirror::Refused);
        }
        let mirror = Mirror { base, len, release: linux_release };
        let mut at = base;
        for (piece, fd) in pieces.iter().zip(files) {
            if !crate::native::map_mirror(at, piece.bytes, fd, piece.offset) {
                return Err(NoMirror::Refused);
            }
            at += piece.bytes;
        }
        Ok(mirror)
    }
    fn section_gone(&self, section: usize) {
        crate::native::file_gone(section);
    }
}
