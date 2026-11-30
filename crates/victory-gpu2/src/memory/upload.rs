//! Upload arenas: memory for `AllocateUploadX` (lists' small uploads the
//! title's shaders reach by address). Translated shaders address 40 bits,
//! so it lives in [4 GiB, 2^37), in one write-watched arena that wraps (the
//! old core's placement, 2.3's wrapping stand-in). The arena is a mirror
//! region of its own, bound once: what the title writes there goes up with
//! the harvest like any title memory, and shaders read it in the mirror.

use std::sync::Mutex;

/// The arena: 64 MiB, wrapping. The title writes ~11 KB a frame here
/// (digest section 7) and never gives any back, so a piece is reused only
/// after thousands of frames, long after the card read it.
const ARENA: usize = 64 << 20;

struct Arena {
    base: usize,
    next: usize,
}

static ARENA_AT: Mutex<Option<Arena>> = Mutex::new(None);

/// Fresh, zeroed, write-watched memory in [4 GiB, 2^37).
fn reserve(len: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{
        MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER, MEM_RESERVE, MemExtendedParameterAddressRequirements,
        PAGE_READWRITE, VirtualAlloc2,
    };
    const MEM_WRITE_WATCH: u32 = 0x20_0000;
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: (1usize << 32) as *mut _,
        HighestEndingAddress: ((1usize << 37) - 1) as *mut _,
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: one extended parameter, living through the call.
    let at = unsafe {
        VirtualAlloc2(
            std::ptr::null_mut(),
            std::ptr::null(),
            len,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
            &mut parameter,
            1,
        )
    } as usize;
    (at != 0).then_some(at)
}

/// `bytes` of upload memory at `align`: its address. The arena is made at
/// the first call (a mirror region, bound if the card side is there; else
/// bound by [`bind_arena`] once it is).
pub(crate) fn allocate(bytes: u64, align: u64) -> Option<u64> {
    let align = align.max(16).next_power_of_two() as usize;
    let bytes = bytes as usize;
    if bytes == 0 || bytes > ARENA / 4 {
        return None;
    }
    let mut arena = ARENA_AT.lock().unwrap_or_else(|e| e.into_inner());
    if arena.is_none() {
        let base = reserve(ARENA)?;
        let spine = super::spine();
        if spine.dir.add(base as u64, ARENA as u64, super::directory::RegionKind::Watched).is_ok()
            && let Some(c) = super::card::card()
        {
            c.bind(base as u64, ARENA as u64);
        }
        tracing::info!(bytes = ARENA, "upload arena (lists' uploads, reached by address)");
        *arena = Some(Arena { base, next: 0 });
    }
    let a = arena.as_mut().expect("made above");
    let mut at = (a.base + a.next).next_multiple_of(align);
    if at + bytes > a.base + ARENA {
        at = a.base;
        crate::gauges::UPLOAD_WRAPS.add(1);
        tracing::warn!(frame = crate::frame::current(), wraps = crate::gauges::UPLOAD_WRAPS.get(), "upload arena wrapped");
    }
    {
        use crate::gauges::*;
        UPLOAD_CALLS.add(1);
        UPLOAD_BYTES.add(bytes as u64);
        UPLOAD_PAD.add((at - (a.base + a.next).min(at)) as u64);
        UPLOAD_MAX_ALIGN.max(align as u64);
        UPLOAD_MAX_BYTES.max(bytes as u64);
    }
    a.next = at + bytes - a.base;
    crate::gauges::UPLOAD_NEXT.set(a.next as u64);
    Some(at as u64)
}

/// The card side was made after the arena: the arena is bound now.
pub(crate) fn bind_arena() {
    if let (Some(a), Some(c)) = (ARENA_AT.lock().unwrap_or_else(|e| e.into_inner()).as_ref(), super::card::card()) {
        c.bind(a.base as u64, ARENA as u64);
    }
}

/// Upload memory is never given back (the arena wraps): nothing to do.
pub(crate) fn free(at: u64, bytes: u64) {
    let _ = (at, bytes);
}
