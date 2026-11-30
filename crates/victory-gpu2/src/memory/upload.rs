//! Upload arenas: memory for `AllocateUploadX` (lists' small uploads the
//! title's shaders reach by address). Translated shaders address 40 bits,
//! so it lives in [4 GiB, 2^37), in write-watched arenas of 4 MiB (forked
//! from the old core's `upload.rs`). Each arena is a mirror region of its
//! own, bound when it is made: what the title writes there goes up with the
//! harvest like any title memory, and shaders read it in the mirror.

use std::sync::Mutex;

const BLOCK: usize = 64 << 10;
const ARENA: usize = 4 << 20;

struct Arena {
    at: usize,
    taken: Vec<bool>,
}

static ARENAS: Mutex<Vec<Arena>> = Mutex::new(Vec::new());

fn gap(taken: &[bool], n: usize) -> Option<usize> {
    let mut free = 0;
    for (i, &t) in taken.iter().enumerate() {
        free = if t { 0 } else { free + 1 };
        if free == n {
            return Some(i + 1 - n);
        }
    }
    None
}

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

/// `bytes` of upload memory at `align` (at most 64 KiB; blocks are 64 KiB
/// aligned), zeroed: its address. Given back with [`free`].
pub(crate) fn allocate(bytes: u64, align: u64) -> Option<u64> {
    if align > BLOCK as u64 {
        return None;
    }
    let len = bytes as usize;
    let n = len.max(1).div_ceil(BLOCK);
    let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
    let found = arenas.iter().enumerate().find_map(|(a, arena)| Some((a, gap(&arena.taken, n)?)));
    let (a, first) = match found {
        Some(place) => place,
        None => {
            let blocks = n.max(ARENA / BLOCK);
            let at = reserve(blocks * BLOCK)?;
            let spine = super::spine();
            if spine.dir.add(at as u64, (blocks * BLOCK) as u64, super::directory::RegionKind::Watched).is_ok()
                && let Some(c) = super::card::card()
            {
                c.bind(at as u64, (blocks * BLOCK) as u64);
            }
            tracing::info!(bytes = blocks * BLOCK, "upload arena (lists' uploads, reached by address)");
            arenas.push(Arena { at, taken: vec![false; blocks] });
            (arenas.len() - 1, 0)
        }
    };
    let arena = &mut arenas[a];
    arena.taken[first..first + n].fill(true);
    let at = arena.at + first * BLOCK;
    // SAFETY: our committed arena memory, `len` bytes from a free block.
    unsafe { std::ptr::write_bytes(at as *mut u8, 0, len) };
    Some(at as u64)
}

/// Gives back upload memory from [`allocate`] (`bytes` as asked).
pub(crate) fn free(at: u64, bytes: u64) {
    let at = at as usize;
    let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(arena) = arenas.iter_mut().find(|a| (a.at..a.at + a.taken.len() * BLOCK).contains(&at)) {
        let first = (at - arena.at) / BLOCK;
        let n = (bytes as usize).max(1).div_ceil(BLOCK).min(arena.taken.len() - first);
        arena.taken[first..first + n].fill(false);
    }
}
