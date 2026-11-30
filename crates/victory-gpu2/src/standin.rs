//! Stand-ins for the families that sessions 2.4-2.7 write, so that the title
//! boots on the line of session 2.3 before they exist. shortcut: **every
//! item here** (ledger, `docs/phase2-ledger.md`), and the file goes once
//! its last item has moved to the module that owns it:
//!
//! | Here | Owner who replaces it |
//! |---|---|
//! | page pools registered, nothing more | 2.4 (`memory`) |
//!
//! Each owner's `fill_device` runs after this one's ([`fill_device`] is
//! chained first in `device::FUNCTIONS`), so a slot an owner writes wins
//! over the stand-in without editing this file; the owner then deletes the
//! stand-in and its ledger row.
//!
//! (Resources and heaps were here until session 2.5 moved them to
//! `resource`; the upload arena went in 2.8c (`list::record::Uploads`); descriptors went to `descriptor` in 2.6, pipelines to `pipeline` in 2.7.) The stand-ins are forked from the old core
//! with everything that touches the host cut
//! away: what the title reads back (addresses, sizes, descriptions, slot
//! bytes it copies) stays as the old core gives it.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::Mutex;

use crate::object::{E_INVALIDARG, HRESULT, S_OK, This};

/// The device slots the stand-ins fill. Chained **first** in
/// `device::FUNCTIONS`, so the owning module's own `fill_device` overrides.
pub(crate) const fn fill_device(mut f: [*const (); 160]) -> [*const (); 160] {
    // Page pools (2.4).
    f[74] = register_page_pool as *const (); // 0x250
    f[75] = unregister_page_pool as *const (); // 0x258
    f
}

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
