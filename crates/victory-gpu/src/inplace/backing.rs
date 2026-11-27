//! The platform's part of title memory in place: showing title pages again
//! at an address of ours (a mirror), so that a heap can be opened there.
//!
//! The card's driver takes a range of host memory only if every page of it
//! is present and writable when the heap is opened; a driver that cannot
//! take it may hand out other memory without a word (vkd3d-proton does:
//! `vkd3d_import_host_memory` falls back to a fresh allocation and reports
//! success). The title's own addresses do not meet that rule by themselves
//! (our guards make view memory read-only, unmapped pages lie between
//! views). A mirror meets it by construction: every page is mapped by us,
//! read-write, and nothing else changes it; where the title shows nothing
//! the mirror shows a filler page of ours.
//!
//! What is generic lives in `inplace`; what a platform must give is
//! [`Backing`]:
//! - Linux (Wine): the native helper maps the section's unix file at our
//!   address (`crate::native::map_mirror`), in a reservation made through
//!   Wine, which keeps seeing its reservation there.
//! - Windows: none yet ([`NoBacking`]: every ask takes the copy). A real
//!   one would map views of the title's sections into a placeholder of ours
//!   (`MapViewOfFile3` with `MEM_REPLACE_PLACEHOLDER`, one per piece); the
//!   Direct3D runtime opens a view of a section only if the section is made
//!   with `SEC_COMMIT` (the page pool is made with `SEC_RESERVE` today, see
//!   the top of `inplace`), so that change comes first.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows_sys::Win32::System::Memory as mem;

const K64: usize = 64 << 10;

/// What one stretch of a mirror shows, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Piece {
    /// `bytes` of section `section` (its handle) from `offset`.
    Section { section: usize, offset: u64, bytes: usize },
    /// `bytes` (whole 64 KiB pages) the title shows nothing at: the filler.
    Hole(usize),
}

impl Piece {
    pub(crate) fn bytes(&self) -> usize {
        match *self {
            Piece::Section { bytes, .. } | Piece::Hole(bytes) => bytes,
        }
    }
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

/// A mirror, released when dropped (after the heap opened on it: what the
/// driver locked stays locked until then whatever the address shows).
pub(crate) struct Mirror {
    pub(crate) base: usize,
    pub(crate) len: usize,
    release: fn(usize, usize),
}

impl Drop for Mirror {
    fn drop(&mut self) {
        let started = crate::clock::Instant::now();
        (self.release)(self.base, self.len);
        super::RELEASED[0].fetch_add(started.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
        super::RELEASED[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl std::fmt::Debug for Mirror {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Mirror({} KiB)", self.len >> 10)
    }
}

/// A platform's way to make mirrors.
pub(crate) trait Backing: Sync {
    /// Shows `pieces` one after another from a fresh address of ours,
    /// read-write; every piece a whole number of 64 KiB pages.
    fn mirror(&self, pieces: &[Piece]) -> Result<Mirror, NoMirror>;
    /// A short name for the log.
    fn name(&self) -> &'static str;
}

/// The platform's backing.
pub(crate) fn backing() -> &'static dyn Backing {
    if crate::native::on() { &LINUX } else { &NoBacking }
}

/// No mirrors: the copy path.
pub(crate) struct NoBacking;

impl Backing for NoBacking {
    fn mirror(&self, _: &[Piece]) -> Result<Mirror, NoMirror> {
        Err(NoMirror::Unsupported)
    }
    fn name(&self) -> &'static str {
        "none"
    }
}

/// Linux under Wine, through the native helper.
pub(crate) struct LinuxBacking;

static LINUX: LinuxBacking = LinuxBacking;

/// A committed section of ours, one 64 KiB page, and its unix file: what
/// a mirror shows where the title shows nothing. Made once, kept.
fn filler() -> Option<i64> {
    static FILLER: OnceLock<Option<i64>> = OnceLock::new();
    *FILLER.get_or_init(|| {
        let invalid = windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        // SAFETY: a plain creation; the handle is kept for the run (the
        // file behind it must stay while mirrors show it).
        let handle = unsafe { mem::CreateFileMappingW(invalid, std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_COMMIT, 0, K64 as u32, std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        crate::native::file_of(handle as usize)
    })
}

fn linux_release(base: usize, len: usize) {
    crate::native::unmap_mirror(base, len);
    // SAFETY: our reservation, inaccessible again.
    unsafe { mem::VirtualFree(base as *mut c_void, 0, mem::MEM_RELEASE) };
}

impl Backing for LinuxBacking {
    fn mirror(&self, pieces: &[Piece]) -> Result<Mirror, NoMirror> {
        let len: usize = pieces.iter().map(Piece::bytes).sum();
        if len == 0 || !len.is_multiple_of(K64) {
            return Err(NoMirror::Refused);
        }
        // The files first: nothing is reserved for an ask that cannot be met.
        let mut files = Vec::with_capacity(pieces.len());
        for piece in pieces {
            files.push(match *piece {
                Piece::Section { section, .. } => crate::native::file_of(section).ok_or(NoMirror::NoFile)?,
                Piece::Hole(_) => filler().ok_or(NoMirror::NoFile)?,
            });
        }
        // SAFETY: a reservation of our own.
        let base = unsafe { mem::VirtualAlloc(std::ptr::null(), len, mem::MEM_RESERVE, mem::PAGE_NOACCESS) } as usize;
        if base == 0 {
            return Err(NoMirror::Refused);
        }
        let mirror = Mirror { base, len, release: linux_release };
        let mut at = base;
        for (piece, fd) in pieces.iter().zip(files) {
            let done = match *piece {
                Piece::Section { offset, bytes, .. } => crate::native::map_mirror(at, bytes, fd, offset),
                // The filler page, once per page.
                Piece::Hole(bytes) => (0..bytes / K64).all(|k| crate::native::map_mirror(at + k * K64, K64, fd, 0)),
            };
            if !done {
                return Err(NoMirror::Refused);
            }
            at += piece.bytes();
        }
        Ok(mirror)
    }
    fn name(&self) -> &'static str {
        "Linux native helper"
    }
}
