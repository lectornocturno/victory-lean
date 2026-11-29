//! What is left of the title's writes beside the guards (`memcpy`,
//! `memmove`, `memset` and faulting stores done through our own view of the
//! pages: switches, off in every play build): a descriptor the title copied
//! is put back by [`put`], and the names other modules still use.
//! LEAN-SWEEP: a later pass removes the stubs with their callers.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Diagnostics, since the start: copies of the title's that put bytes beside
/// the guards, blocks they did so in, blocks they opened instead; stores done
/// beside the guards, faulting stores not understood, and blocks opened
/// because too many came; stores and parts of copies that left the memory as
/// it was, and were not made; descriptors copied onto themselves (the only
/// one counted now).
pub(crate) static DONE: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

/// What the title's import of `name`, which the host has at `address`, is
/// bound to: the host's own. LEAN-SWEEP
pub fn import(_name: &str, address: usize) -> usize {
    address
}

/// The most a block takes of copies beside its guard before it is opened.
/// LEAN-SWEEP: read only by `crate::watch` code that nothing calls now.
#[allow(dead_code)]
pub(crate) const MOST: u32 = 32;

/// Bytes of the title's that we put into its memory for it (a descriptor it
/// has copied): as a copy of its own, but what is there already is never
/// written.
///
/// # Safety
/// `[from, from + n)` and `[to, to + n)` are the title's.
pub(crate) unsafe fn put(to: *mut u8, from: *const u8, n: usize) {
    // SAFETY: by the caller.
    unsafe {
        if std::slice::from_raw_parts(to.cast_const(), n) == std::slice::from_raw_parts(from, n) {
            DONE[8].fetch_add(1, Relaxed);
            return;
        }
        std::ptr::copy(from, to, n);
    }
}

/// The places with the most faulting stores done beside the guards: none.
/// LEAN-SWEEP
#[cfg(feature = "diagnostics")]
pub(crate) fn busiest() -> String {
    String::new()
}

/// What was a store done beside the guards: the block is opened instead.
/// LEAN-SWEEP
pub(crate) fn store(_context: &mut windows_sys::Win32::System::Diagnostics::Debug::CONTEXT, _at: usize) -> bool {
    false
}
