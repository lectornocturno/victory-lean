//! The title's own host memory questions and frees (`VirtualQuery`,
//! `VirtualQueryEx`, `VirtualFree`), which pass straight to the host unless
//! native remapping is on ([`super::native_remap`]). Then, in the title's
//! pool reservations, Wine sees only its placeholder where views are
//! mapped natively, so:
//! - a question about that memory is answered from our table;
//! - a placeholder split (`MEM_PRESERVE_PLACEHOLDER`) over a native view is
//!   refused, as the host refuses a split over a view (Wine would make the
//!   view's pages reserved again);
//! - a release (`MEM_RELEASE`) of a placeholder lets go of the native views
//!   in what Wine releases, and our table forgets them first.
//!
//! Each kind of call that meets the pool is counted and said in the log (the
//! first, then every 1,024th).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, HANDLE, SetLastError};
use windows_sys::Win32::System::Memory::{self as host, MEMORY_BASIC_INFORMATION};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::core::BOOL;

use super::{physical, shown_mut};

/// `VirtualFree`: join adjacent placeholders (not in windows-sys).
const MEM_COALESCE_PLACEHOLDERS: u32 = 1;

/// Calls that met the pool: queries, splits passed on, splits refused,
/// releases, other frees.
static MET: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const KIND: [&str; 5] = ["queries", "splits passed on", "splits refused (a native view there)", "releases", "other frees"];

fn met(kind: usize) {
    let n = MET[kind].fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_multiple_of(1024) {
        tracing::info!(calls = n, "native remap: the title's own memory calls on its pool: {}", KIND[kind]);
    }
}

fn answer(address: *const c_void, out: *mut MEMORY_BASIC_INFORMATION, len: usize) -> Option<usize> {
    let info = victory_gpu::native::query(address as usize)?;
    if out.is_null() || len < size_of::<MEMORY_BASIC_INFORMATION>() {
        return None; // the host says what is wrong
    }
    met(0);
    // SAFETY: the title passes room for `len` bytes, checked above.
    unsafe { out.write(info) };
    Some(size_of::<MEMORY_BASIC_INFORMATION>())
}

pub extern "system" fn VirtualQuery(address: *const c_void, out: *mut MEMORY_BASIC_INFORMATION, len: usize) -> usize {
    if let Some(n) = answer(address, out, len) {
        return n;
    }
    // SAFETY: the title's own arguments.
    unsafe { host::VirtualQuery(address, out, len) }
}

pub extern "system" fn VirtualQueryEx(
    process: HANDLE,
    address: *const c_void,
    out: *mut MEMORY_BASIC_INFORMATION,
    len: usize,
) -> usize {
    // Our own process only (the pseudo handle or its id's handle).
    // SAFETY: plain lookups of process ids.
    let ours = process == unsafe { GetCurrentProcess() }
        || unsafe {
            windows_sys::Win32::System::Threading::GetProcessId(process)
                == windows_sys::Win32::System::Threading::GetCurrentProcessId()
        };
    if ours && let Some(n) = answer(address, out, len) {
        return n;
    }
    // SAFETY: the title's own arguments.
    unsafe { host::VirtualQueryEx(process, address, out, len) }
}

/// The title's `VirtualFree` (after what the GPU side noted of the memory
/// went, `super::title_virtual_free`).
pub(super) fn virtual_free(address: *mut c_void, size: usize, kind: u32) -> BOOL {
    let at = address as usize;
    if victory_gpu::native::query(at).is_some() {
        if kind & host::MEM_PRESERVE_PLACEHOLDER != 0 {
            let end = at.saturating_add(size);
            let viewed = {
                let p = physical();
                let first = p.views.range(..=at).next_back().is_some_and(|(b, (l, _))| b + l > at);
                first || p.views.range(at..end).next().is_some()
            };
            if viewed {
                met(2);
                // SAFETY: plain call.
                unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
                return 0;
            }
            met(1);
        } else if kind & host::MEM_RELEASE != 0 && kind & MEM_COALESCE_PLACEHOLDERS == 0 {
            met(3);
            // What Wine lets go of: its placeholder region from `at` on.
            // SAFETY: plain data filled in by the query.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: a valid out pointer of the right size.
            let n = unsafe { host::VirtualQuery(address, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
            if n != 0 && info.AllocationBase as usize == at {
                forget(at, at + info.RegionSize);
            }
        } else {
            met(4);
        }
    }
    // SAFETY: the title's own arguments.
    unsafe { host::VirtualFree(address, size, kind) }
}

/// The host is about to let go of `[from, to)`: the native views there are
/// forgotten (where their pages show, the GPU side told) and so is the
/// reservation.
fn forget(from: usize, to: usize) {
    let mut p = physical();
    let _changing = victory_gpu::title_memory_remapping();
    let hit: Vec<usize> = p.views.range(from..to).map(|(&a, _)| a).collect();
    for at in hit {
        let Some((size, slice)) = p.views.remove(&at) else { continue };
        shown_mut().forget(at, size, &slice);
        victory_gpu::title_memory_unmapping(at, size);
    }
    victory_gpu::native::released(from, to);
}
