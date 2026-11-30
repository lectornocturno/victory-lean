//! Stand-ins for the families that sessions 2.4-2.7 write, so that the title
//! boots on the line of session 2.3 before they exist. shortcut: **every
//! item here** (ledger, `docs/phase2-ledger.md`), and the file goes once
//! its last item has moved to the module that owns it:
//!
//! | Here | Owner who replaces it |
//! |---|---|
//! //! | pipelines as title objects only, nothing made on the host | 2.7 (`pipeline`) |
//! | page pools registered, nothing more | 2.4 (`memory`) |
//! | upload memory from one wrapping arena | 2.4 (`memory::allocate_upload`) |
//!
//! Each owner's `fill_device` runs after this one's ([`fill_device`] is
//! chained first in `device::FUNCTIONS`), so a slot an owner writes wins
//! over the stand-in without editing this file; the owner then deletes the
//! stand-in and its ledger row.
//!
//! (Resources and heaps were here until session 2.5 moved them to
//! `resource`.) The stand-ins are forked from the old core (`descriptor.rs`,
//! `pipeline.rs`) with everything that touches the host cut
//! away: what the title reads back (addresses, sizes, descriptions, slot
//! bytes it copies) stays as the old core gives it.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::Mutex;

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PAGEABLE_IIDS, PIPELINE, S_OK, Table, This, guid};
use crate::resource::sizes::Memory;

/// The device slots the stand-ins fill. Chained **first** in
/// `device::FUNCTIONS`, so the owning module's own `fill_device` overrides.
pub(crate) const fn fill_device(mut f: [*const (); 160]) -> [*const (); 160] {
    // Pipelines (2.7).
    f[10] = create_pipeline as *const (); // 0x50 graphics
    f[11] = create_pipeline as *const (); // 0x58 compute
    f[62] = create_compute_x as *const (); // 0x1f0
    f[86] = create_pipeline as *const (); // 0x2b0 stream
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


    #[test]
    fn uploads_are_aligned_and_wrap() {
        let a = upload(100, 256) as usize;
        let b = upload(100, 256) as usize;
        assert!(a.is_multiple_of(256) && b.is_multiple_of(256) && b > a);
        assert!(upload(0, 16).is_null());
    }
}
