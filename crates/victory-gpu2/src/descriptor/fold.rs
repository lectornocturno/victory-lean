//! The fixed fold of the title's view heap into the host's (session D2, `docs/D1-HEAP-FOLD.md`
//! option 1; the map itself is `victory_shader::emit::HeapFold`).
//!
//! The title's shader-visible view heap has 1,245,184 slots; this card's largest host heap has
//! 1,041,451 (D2's `heaplimit` proof), its last the null slot. The heap census (digest 50) found
//! two stretches the title never writes (chunks 66-159 and 167-175 of 2,048 slots); the title
//! slots past the host's room move into them. Fixed at device creation:
//!
//! - the translator folds the heap indices shaders compute (`set_view_heap_fold`);
//! - the host heap of a title heap of exactly [`TITLE_SLOTS`] makes title slot `t`'s view in host
//!   slot `fold.host(t)` (`host::HostHeap`);
//! - a table's base is folded where the list binds it (`bind.rs` `user_word`).
//!
//! Nothing is made or copied per draw. Three alarms, on the descriptor line (target
//! `descriptor`): a title view written into a hole (not made: the fold would collide), a table
//! whose slots cross a piece, and lanes whose computed index fell into a hole (shaders count them
//! in [`guard_count`]'s buffer). Any of them above 0: the fixed fold does not hold for that
//! content (`docs/D1-HEAP-FOLD.md`: option 2). Off with `VICTORY_HEAP_FOLD=0` (the heap capped
//! as before).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use victory_shader::emit::HeapFold;

/// The title heap the fold is for (the house's census, digest 50).
pub const TITLE_SLOTS: u32 = 1_245_184;
/// The end of the title's shader-indexed pool (chunks 0-159): the slots shaders index themselves
/// grow from the bottom; its top was never seen used. Its high-water at the house differs run to
/// run (N2, I): 0x20807 (`n2-census2`), 0x20c83 (D1's census), at least 0x2100e (`i2-chain1`).
pub const POOL_END: u32 = 0x50000;
/// D2's hole A start (chunk 66): the fold keeps the pool its own slots at least this far.
pub const POOL_KEPT: u32 = 0x21000;
/// The never-used stretch between the small table block and the ring (chunks 167-175).
pub const HOLE_B: (u32, u32) = (0x53800, 18_432);
/// The title hands out its tables by chunks of 64 KiB (2,048 slots).
pub const CHUNK: u32 = 2048;
/// Title slots past each seam kept twice (N2): the longest table the census saw is 258 slots
/// (`n2-census2`: 57.6 M tables), so a table starting before a seam reads at most 257 past it. The
/// title's tables do cross chunk edges (digest 52; the census: 216 of the ring's 431 edges), so a
/// seam with no twin splits tables wherever it is put.
pub const TWIN: u32 = 257;

/// N2's layout for a host room of `room` title slots: the identity piece up to the room less the
/// twin and the sink (its seam off a chunk: the twin makes any seam safe); hole B first, with a
/// twin behind it; the rest at the top of the shader-indexed pool, so that the pool's growth from
/// below meets the moved slots as late as it can. The pool's slots below the moved block are its
/// own (identity). None when the pool would keep less than [`POOL_KEPT`].
///
/// shortcut: (ledger, N2) the pool's high-water is a fact about this scene: past the moved
/// block's start a view the title writes there is not made and reads null (alarm 1, with its
/// slots on the descriptor line), and computed indices there read null (alarm 3).
pub fn layout(room: u32) -> Option<[(u32, u32); 2]> {
    let identity_end = room.checked_sub(TWIN + 1)?;
    let need = TITLE_SLOTS.checked_sub(identity_end)?;
    let b_take = HOLE_B.1 - TWIN;
    let a_len = need.saturating_sub(b_take);
    let a_start = POOL_END.checked_sub(a_len)?;
    (a_start >= POOL_KEPT).then_some([HOLE_B, (a_start, a_len)])
}

static FOLD: OnceLock<Option<HeapFold>> = OnceLock::new();

/// Whether the fold is wanted: on unless `VICTORY_HEAP_FOLD=0`.
fn wanted() -> bool {
    std::env::var("VICTORY_HEAP_FOLD").map_or(true, |v| v != "0")
}

/// At device creation, with the host view heaps' size `views` (the last slot null): the fold, told
/// to the translator (before any pipeline). `room` is the title slots the host heap holds below
/// its own slots (the null slot). Once.
pub(crate) fn init(views: u32, room: u32) -> Option<HeapFold> {
    *FOLD.get_or_init(|| {
        let holes = layout(room);
        let fold = if wanted() { holes.and_then(|h| HeapFold::new(TITLE_SLOTS, room, views - 1, &h, 1, TWIN)) } else { None };
        victory_shader::emit::set_view_heap_fold(fold);
        // The hole alarms are left out of translations unless `VICTORY_HOLE_ALARMS=1` (the PM's
        // decision, 2026-12-02, digest 60): every lane's atomic add on one dword cost the title's
        // lists ~6 ms of card time a frame at the house. Diagnostic runs that watch the fold turn
        // them on.
        let alarms = std::env::var("VICTORY_HOLE_ALARMS").is_ok_and(|v| v.trim() == "1");
        victory_shader::emit::set_no_hole_alarms(!alarms);
        if alarms {
            tracing::info!("view heap fold: hole alarms placed in translations (VICTORY_HOLE_ALARMS=1)");
        } else {
            tracing::info!("view heap fold: hole alarms off (the default; VICTORY_HOLE_ALARMS=1 places them): alarm 3 cannot fire, alarm 1 counts views written into holes");
        }
        match &fold {
            Some(f) => tracing::info!(
                views,
                identity_end = f.identity_end,
                moved = TITLE_SLOTS - f.identity_end,
                twin = f.twin,
                pool_kept_to = f.moves.iter().filter(|m| m.len > 0).map(|m| m.to).min().unwrap_or(0),
                "view heap fold: title slots past the host's room move into the title's holes"
            ),
            None if wanted() => tracing::warn!(views, room, "view heap fold: the holes cannot take what lies past the host's room; no fold"),
            None => tracing::warn!("view heap fold off (VICTORY_HEAP_FOLD=0)"),
        }
        fold
    })
}

/// The fold, once the device is made.
pub(crate) fn fold() -> Option<HeapFold> {
    FOLD.get().copied().flatten()
}

/// The fold for a title view heap of `title_count` slots: only the heap it was made for.
pub(crate) fn for_heap(title_count: u32) -> Option<HeapFold> {
    fold().filter(|f| f.top == title_count)
}

/// Alarm 1: makes of a title slot inside a hole that holds a view (not made).
pub(crate) static HOLE_WRITES: AtomicU64 = AtomicU64::new(0);
/// Alarm 2: tables bound whose slots cross a piece.
pub(crate) static CROSSING: AtomicU64 = AtomicU64::new(0);
/// Draws and dispatches with a table whose slots read the null slot (a table past the title's top
/// or starting in a hole; with the fold off: past the host's cap): [draws, dispatches].
pub(crate) static NULL_TABLES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A title view written into hole slot `index` (alarm 1): counted, said once.
pub(crate) fn hole_write(index: u32) {
    note_hole_slot(index);
    if HOLE_WRITES.fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::error!(index, "view heap fold: the title wrote a view into a hole; its slot is not made (the fixed fold does not hold here)");
    }
}

/// Alarm 1's slots (N2): the distinct hole slots the title wrote a view into, and the lowest and
/// highest (a make is retried at each sync, so the count of makes says little about the reach).
static HOLE_SLOTS: std::sync::Mutex<(Vec<u64>, u32, u32, u32)> = std::sync::Mutex::new((Vec::new(), 0, u32::MAX, 0));

fn note_hole_slot(index: u32) {
    let mut g = HOLE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let (bits, distinct, low, high) = &mut *g;
    if bits.is_empty() {
        bits.resize(TITLE_SLOTS.div_ceil(64) as usize, 0);
    }
    if let Some(w) = bits.get_mut(index as usize / 64)
        && *w & 1 << (index % 64) == 0
    {
        *w |= 1 << (index % 64);
        *distinct += 1;
        *low = (*low).min(index);
        *high = (*high).max(index);
    }
}

/// Alarm 1's slots: distinct, lowest, highest (None: none).
pub(crate) fn hole_slots() -> Option<(u32, u32, u32)> {
    let g = HOLE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    (g.1 > 0).then_some((g.1, g.2, g.3))
}

/// A draw (`compute` false) or dispatch read a table with null slots.
pub(crate) fn null_table(compute: bool) {
    NULL_TABLES[usize::from(compute)].fetch_add(1, Ordering::Relaxed);
}

/// A table crossing a piece was bound (alarm 2): counted, said once.
pub(crate) fn crossing(first: u32, last: u32) {
    if CROSSING.fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::error!(first, last, "view heap fold: a table crosses a piece of the fold (its slots past the piece read other views)");
    }
}

#[cfg(windows)]
mod guard {
    use std::sync::OnceLock;

    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

    /// Alarm 3's buffer: shaders add to dword 0; on a CPU-readable heap, mapped for good.
    struct Guard {
        _buffer: ID3D12Resource,
        gpu: u64,
        cpu: *const u32,
    }
    // SAFETY: D3D12 objects are free-threaded; `cpu` is read with volatile loads only.
    unsafe impl Send for Guard {}
    unsafe impl Sync for Guard {}

    static GUARD: OnceLock<Option<Guard>> = OnceLock::new();

    fn guard() -> Option<&'static Guard> {
        GUARD
            .get_or_init(|| {
                let device = super::super::device()?;
                let props = D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_CUSTOM,
                    CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                    MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                    ..Default::default()
                };
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: 65_536,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    ..Default::default()
                };
                let mut made: Option<ID3D12Resource> = None;
                // SAFETY: valid descriptions; the out pointer is ours.
                if let Err(e) = unsafe {
                    device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, None, &mut made)
                } {
                    tracing::error!(%e, "view heap fold: no alarm buffer (computed indices into a hole are not counted)");
                    return None;
                }
                let buffer = made?;
                let mut cpu = std::ptr::null_mut();
                // SAFETY: a buffer on a CPU-readable heap, mapped once for good; zeroed here before any
                // shader can see it.
                unsafe {
                    if buffer.Map(0, None, Some(&mut cpu)).is_err() || cpu.is_null() {
                        tracing::error!("view heap fold: the alarm buffer does not map");
                        return None;
                    }
                    std::ptr::write_bytes(cpu.cast::<u8>(), 0, 65_536);
                }
                // SAFETY: as above.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                Some(Guard { _buffer: buffer, gpu, cpu: cpu as *const u32 })
            })
            .as_ref()
    }

    /// The card address of the alarm buffer (bound as `u<SLOT_HEAP_GUARD>`).
    pub(crate) fn guard_gpu() -> Option<u64> {
        guard().map(|g| g.gpu)
    }

    /// Lanes that computed an index into a hole, since the start (alarm 3).
    pub(crate) fn guard_count() -> u64 {
        // SAFETY: inside the mapping; written by the card, read as it stands.
        GUARD.get().and_then(|g| g.as_ref()).map_or(0, |g| u64::from(unsafe { g.cpu.read_volatile() }))
    }
}
#[cfg(windows)]
pub(crate) use guard::{guard_count, guard_gpu};
#[cfg(not(windows))]
pub(crate) fn guard_count() -> u64 {
    0
}

/// The alarms since the start: [hole writes, crossing tables, computed indices into a hole].
pub(crate) fn alarms() -> [u64; 3] {
    [HOLE_WRITES.load(Ordering::Relaxed), CROSSING.load(Ordering::Relaxed), guard_count()]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This card: 1,041,451 views (D2's `heaplimit`), less the null slot and M3's 257.
    const ROOM: u32 = 1_041_451 - 1 - 257;

    #[test]
    fn the_layout_fits_this_card_with_the_pool_kept_past_d2_s_hole() {
        let holes = layout(ROOM).expect("fits");
        assert_eq!(holes[0], HOLE_B);
        let f = HeapFold::new(TITLE_SLOTS, ROOM, 1_041_450, &holes, 1, TWIN).expect("fold");
        assert_eq!(f.identity_end, ROOM - TWIN - 1);
        assert_eq!(f.moves[1].from + f.moves[1].len, TITLE_SLOTS);
        assert_eq!(f.moves[1].to + f.moves[1].len, POOL_END);
        // The pool keeps 6,438 slots past D2's hole A start (0x21000), 8,479 past n2-census2's top.
        assert_eq!(f.moves[1].to - POOL_KEPT, 6_438);
        assert!(f.sink < ROOM);
    }

    #[test]
    fn no_layout_when_the_pool_would_lose_d2_s_part() {
        // The portable 1,000,000-view heap: 41k fewer title slots; the pool would give up more.
        assert_eq!(layout(1_000_000 - 1 - 257), None);
        // A twin's worth of room less still fits; two thousand less still keeps the pool to D2's start.
        assert!(layout(ROOM - 2_000).is_some());
        assert_eq!(layout(ROOM - 7_000), None);
    }
}
