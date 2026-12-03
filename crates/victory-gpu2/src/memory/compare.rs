//! The card-side compare (session 2.8b, step 7; spec
//! `s28b/COMPARE-SPEC.md`): what the card changed in the tiles it writes is
//! found **on the card**, and only that crosses the bus.
//!
//! **Where this departs from the spec, and why** (each the smallest change
//! that keeps the landing exact):
//! 1. **A found block lands whole; nothing is clipped to the declared
//!    range.** The shader sets `R := mirror` for the whole 256-byte block it
//!    reports. With a clip, a card result in that block outside the range
//!    (another batch's write that reached the card before this compare ran,
//!    its range handed to the *next* harvest: harvests are done ahead of the
//!    sends) would be taken into `R` and never offered to the landing; the
//!    next compare would see `mirror == R` there and the result would never
//!    reach title memory or "last sent". So every block taken into `R` is
//!    offered whole to `Spine::land_as`, which stores only the bytes that
//!    differ from "last sent" as it was at `through` and that no later
//!    harvest sent: outside the declared range those are card results too
//!    (the mirror differs from "last sent" nowhere else), landed a harvest
//!    early with the right `through` (the compare ran after every sync list
//!    up to `through`, whichever batch wrote the bytes).
//! 2. **One entry per run of blocks, never two entries over one block.** The
//!    ranges of a harvest on one tile are merged where their blocks (rounded
//!    out) overlap or touch ([`Set::new`]). Two entries over one block in
//!    one dispatch would race: one thread reports the block and sets
//!    `R := mirror`, the other then sees no difference.
//! 3. **A barrier between the dispatches of two windows** (on the out
//!    buffer). They share its counter; vkd3d-proton puts no barrier between
//!    dispatches (attack file of design C, finding 7).
//! 4. **The 16 zero bytes for the counter come from a small upload buffer of
//!    the pass's own**, not from the ring (no ring room to find, nothing to
//!    fail). The same buffer holds the 64 KiB of `0xFF` that sets every slot
//!    table to "no slot" when the pass is made (a fresh buffer's zeros would
//!    read as slot 0).
//! 5. **`R` is at most 1 GiB** (`VICTORY_REF_MB` clamped to 64..=1024): a
//!    raw view of more than 2^28 dwords is unproven on this stack
//!    (`scatter`'s windows are that size for the same reason).
//! 6. **Slots are never given back.** A card tile is never un-told
//!    (`Spine::card_writes`), so its slot stays with it; a tile that finds
//!    `R` full has none and keeps the whole-range readback.
//! 7. **The cap runs from 64 to 131,072 blocks** (the spec: 256 to 16,384),
//!    and **after an overflow the next cap is at least the count the card
//!    reported** ([`Caps`]). At the house one harvest in nearly every frame
//!    found more than 16,384 blocks (runs s28b-c2-on1/on2), which no cap
//!    could take in one go; a burst now fits, and what an overflow leaves is
//!    taken whole by the next compare. `VICTORY_COMPARE_CAP_BLOCKS` sets the
//!    ceiling (the out buffer's size).
//! 8. **The dispatch order turns from set to set** ([`Set::rotated`]): the
//!    dispatches share the out buffer's places, so with a fixed order the
//!    low windows would take the cap at every overflow and a higher
//!    window's block could be found every time and taken never (review of
//!    step 2).
//!
//! **The scheme.** `R` is one card buffer cut into 64 KiB slots. A card tile
//! takes a slot at its first whole send ([`TileRef::whole_send`]); from then
//! on every write of ours into its mirror tile is made into its slot too, in
//! the same sync list (the whole send and long runs by a second copy; scatter
//! records by the scatter shader, which finds the slot in a per-window table:
//! `scatter`). So `R == mirror` on every byte the card did not write since
//! the last compare took that byte's block. A slot is **ready** for the
//! compares of harvests after the one whose sync list carried its whole send
//! ([`TileRef::ready`]).
//!
//! A harvest's compare ([`Set`]): one [`Entry`] per run of 256-byte blocks of
//! a tile with a ready slot, one dispatch per 1 GiB mirror window, one group
//! an entry, one thread a block. A thread whose block differs from `R` takes
//! a place in the out buffer (`InterlockedAdd`); below the cap it writes the
//! block's mirror bytes and its (entry, block) there and stores the bytes
//! into `R`; at or above the cap it stores nothing (the block stays
//! different and is found again). The out buffer ([`out_bytes`]: counter,
//! ids, data) is copied to readback staging; [`decode`] reads it.

use std::collections::VecDeque;

use super::TILE;
use super::scatter::{WINDOW, window_of};

/// Bytes of a compare block.
pub const BLOCK: u64 = 256;
/// Blocks of a tile.
pub const TILE_BLOCKS: u32 = (TILE / BLOCK) as u32;
/// Bytes of an entry.
pub const ENTRY_BYTES: u64 = 16;
/// A table entry of a tile with no slot.
pub const NO_SLOT: u32 = u32::MAX;
/// The out buffer's head: the counter (4 bytes) and padding.
pub const HEADER: u64 = 16;
/// Bytes of one found block's id (entry, block).
pub const ID_BYTES: u64 = 8;
/// Bytes of one found block of a find (merge mode, [`Set::pairs`]): the
/// mirror's block, then the base's.
pub const PAIR: u64 = 2 * BLOCK;
/// The cap's floor ([`Caps`]): a quiet harvest's compare copies at most
/// [`out_bytes`] of this to staging (16.9 KB). The spec's 256 made every
/// compare of 256 blocks or more copy 67.6 KB.
pub const CAP_MIN: u32 = 64;
/// The cap's ceiling unless `VICTORY_COMPARE_CAP_BLOCKS` says otherwise: the
/// found blocks the out buffer holds (131,072 blocks: 32 MiB of blocks, an
/// out buffer of 34.6 MB of card memory). The spec's 16,384 (4.2 MB) was
/// passed by one harvest in nearly every frame at the house (runs
/// s28b-c2-on1/on2: 36-41k blocks found a frame), and a burst over the
/// ceiling can only be taken a ceiling at a time.
pub const CAP_MAX: u32 = 131_072;
/// The most `VICTORY_COMPARE_CAP_BLOCKS` may ask for (an out buffer of 277 MB).
pub const CAP_LIMIT: u32 = 1 << 20;
/// Harvests the cap rule looks back over.
pub const HISTORY: usize = 64;

/// The most the history term of [`Caps::cap`] asks for (2.8b's ceiling
/// before fix A): above it only what an overflow owes raises the cap, so one
/// burst does not make the next [`HISTORY`] harvests copy a 20 MB out buffer
/// each (review of the fix lane, 2.8d).
pub const CAP_HISTORY_MAX: u32 = 16_384;
/// Tiles of a window, and the bytes of its slot table (one `u32` a tile).
pub const WINDOW_TILES: u64 = WINDOW / TILE;
pub const TABLE_BYTES: u64 = WINDOW_TILES * 4;
/// Groups in x before a second row begins (a dimension holds 65,535).
const ROW_GROUPS: u32 = 1024;

/// The slots of `R`: handed out in order, never given back.
///
/// shortcut: a slot stays with its card tile for good (a card tile is never
/// un-told, also when its memory is freed), so `R` only fills. A tile that
/// finds it full ([`TileRef::whole_send`] gives None) has no slot and falls
/// back to the whole-range readback at every harvest that names it (ledger:
/// `Slots`; said loudly once, counted `rb_noref_bytes` and `ref_no_room`).
///
/// C2: `R` is a reserved buffer whose tiles are bound as slots are handed
/// out ([`grow_to`]): `bound` slots have card memory under them (the first
/// [`GROW_SLOTS`] from the start), and it is kept at least [`AHEAD_SLOTS`]
/// past the last slot handed out. Before C2 all of `R` (1 GiB) was committed
/// at init, about twice what the house used (digest 35).
#[derive(Debug)]
pub struct Slots {
    count: u32,
    next: u32,
    bound: u32,
}

/// Slots of `R` bound in one step (64 MiB of card memory, one tile-mapping
/// call).
pub const GROW_SLOTS: u32 = 1024;
/// Slots kept bound past the last one handed out: a step is bound when the
/// slot handed out comes within this of the bound mark, so the slot itself
/// is always under card memory, and a step that cannot be bound still
/// leaves every slot handed out bound.
pub const AHEAD_SLOTS: u32 = 256;

/// The bound mark to reach after slot `taken` is handed out with `bound` of
/// `count` slots bound; None: far enough ahead already (or all bound).
pub fn grow_to(taken: u32, bound: u32, count: u32) -> Option<u32> {
    if bound >= count || taken.saturating_add(AHEAD_SLOTS) < bound {
        return None;
    }
    Some(((taken.saturating_add(AHEAD_SLOTS) / GROW_SLOTS).saturating_add(1)).saturating_mul(GROW_SLOTS).min(count))
}

impl Slots {
    /// The slots of an `R` of `bytes` bytes, the first [`GROW_SLOTS`] of
    /// them bound.
    pub fn new(bytes: u64) -> Slots {
        let count = (bytes / TILE).min(u64::from(NO_SLOT - 1)) as u32;
        Slots { count, next: 0, bound: count.min(GROW_SLOTS) }
    }

    /// Slots with card memory under them.
    pub fn bound(&self) -> u32 {
        self.bound
    }

    /// Slot `taken` was just handed out: binds what [`grow_to`] asks through
    /// `bind` (from the bound mark to the new one; it gives the mark it
    /// reached). A step that could not be bound ends `R` there: no slot past
    /// the mark is handed out (those tiles keep the whole-range readback, as
    /// with a full `R`).
    pub fn grow(&mut self, taken: u32, bind: impl FnOnce(u32, u32) -> u32) {
        if let Some(want) = grow_to(taken, self.bound, self.count) {
            let got = bind(self.bound, want).clamp(self.bound, want);
            if got < want {
                self.count = got;
            }
            self.bound = got;
        }
    }

    /// A slot; None: `R` is full.
    pub fn take(&mut self) -> Option<u32> {
        (self.next < self.count).then(|| {
            self.next += 1;
            self.next - 1
        })
    }

    pub fn used(&self) -> u32 {
        self.next
    }

    pub fn count(&self) -> u32 {
        self.count
    }
}

/// A card tile's place in `R`: its slot, and the harvest whose sync list
/// carried the whole send that filled it (none: the slot holds nothing to
/// compare against).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileRef {
    slot: Option<u32>,
    init: Option<u64>,
}

impl TileRef {
    /// The tile goes up whole in harvest `epoch`'s sync list: its slot (taken
    /// now if it has none and `R` has room), which that list fills with the
    /// same bytes. None: no slot (the tile keeps the whole-range readback).
    pub fn whole_send(&mut self, slots: &mut Slots, epoch: u64) -> Option<u32> {
        if self.slot.is_none() {
            self.slot = slots.take();
        }
        self.init = self.slot.map(|_| epoch);
        self.slot
    }

    /// The whole send that filled the slot is void: it never ran (its sync
    /// list was put back or never sent), or the tile's "last sent" is
    /// dropped (`Spine::forget_sent`). Not ready until the next whole send.
    pub fn forget(&mut self) {
        self.init = None;
    }

    /// The slot our own writes into the tile's mirror are made into too:
    /// filled by a whole send (of this harvest or an earlier one).
    pub fn live(&self) -> Option<u32> {
        self.init.and(self.slot)
    }

    /// The slot harvest `epoch`'s compare may use: filled by the sync list
    /// of an earlier harvest (the compare list is the first card work of its
    /// harvest, ahead of its own sync list).
    pub fn ready(&self, epoch: u64) -> Option<u32> {
        match (self.slot, self.init) {
            (Some(s), Some(e)) if e < epoch => Some(s),
            _ => None,
        }
    }

    /// Whether the whole send that filled the slot rode harvest `epoch`'s
    /// sync list.
    pub fn filled_in(&self, epoch: u64) -> bool {
        self.init == Some(epoch)
    }
}

/// A written range's part on one card tile with a ready slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    /// The tile's title address (what [`decode`] gives back).
    pub tile: u64,
    /// The tile's mirror offset.
    pub mirror: u64,
    pub slot: u32,
    /// Bytes `[from, to)` of the tile.
    pub from: u32,
    pub to: u32,
}

/// What the shader reads for one group: blocks `[from, to)` of a tile.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The tile's first dword in its window.
    pub base: u32,
    pub slot: u32,
    /// Blocks: `from` in bits 0-15, `to` in bits 16-31.
    pub span: u32,
    /// The entry's number in its set.
    pub id: u32,
}

impl Entry {
    pub fn blocks(&self) -> std::ops::Range<u32> {
        self.span & 0xFFFF..self.span >> 16
    }
}

/// The entries of one window: `count` from entry `first` of the set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dispatch {
    /// The window's mirror offset.
    pub window: u64,
    pub first: u32,
    pub count: u32,
}

/// One harvest's compare.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Set {
    /// In dispatch order (a window's entries together; which window comes
    /// first, and which entry of a window, turns from set to set:
    /// [`Set::rotated`]); an entry's `id` is its index.
    pub entries: Vec<Entry>,
    /// By entry: its tile's title address.
    pub tiles: Vec<u64>,
    pub dispatches: Vec<Dispatch>,
    /// Blocks compared.
    pub blocks: u64,
    /// The most found blocks the out buffer takes.
    pub cap: u32,
    /// The written ranges the set stands for (title address, bytes): in
    /// flight until it lands, carried again when it overflows.
    pub ranges: Vec<(u64, u64)>,
    /// Merge mode (`harvest::merge`): the set is a **find**. A found block
    /// comes back as the mirror's bytes and then the base's ([`PAIR`] bytes),
    /// and the card leaves the base as it is.
    pub pairs: bool,
    /// Merge mode: the key of the written ranges the set was made for ([`ranges_key`]); a find's
    /// size comes from what the last find of the same key found (`Spine::compare_set`). 0: none.
    pub key: u64,
    /// Merge mode: the size came from finds of the same key (counted `find_keyed` once the set has
    /// its staging).
    pub keyed: bool,
}

/// A key of written ranges, whatever their order: the same pieces hand the same ranges harvest
/// after harvest, so a find of the same key covers the same writes (`Spine::compare_set`). Never 0.
pub fn ranges_key(ranges: &[(u64, u64)]) -> u64 {
    let mut r = ranges.to_vec();
    r.sort_unstable();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (a, n) in r {
        for x in [a, n] {
            h = (h ^ x).wrapping_mul(0x0000_0100_0000_01b3);
            h ^= h >> 29;
        }
    }
    h.max(1)
}

impl Set {
    /// The set for `pieces` (any order). Pieces of one tile whose blocks
    /// (rounded out) overlap or touch become one entry, so no block is in
    /// two. `cap`: the cap for so many blocks ([`Caps::cap`]). Windows and
    /// entries by rising mirror offset ([`rotated`](Self::rotated), turn 0).
    pub fn new(pieces: &[Piece], ranges: Vec<(u64, u64)>, cap: impl FnOnce(u64) -> u32) -> Set {
        Set::rotated(pieces, ranges, 0, cap)
    }

    /// [`new`](Self::new), with the order turned by `turn` (a count of the
    /// sets made: `Spine::compare_set`). The dispatches of a set run one
    /// after another and share the out buffer's places, so when more blocks
    /// differ than the cap, the windows dispatched first take them all. With
    /// the order fixed, the same low windows would win at every harvest for
    /// as long as they kept the cap full, and a block of a later window
    /// would be found every time and taken never. So the window dispatched
    /// first goes round with `turn` (window `turn % windows`, then the
    /// others in rising order, wrapping), and each window's entries begin at
    /// a place that moves with it (the golden-ratio sequence: spread evenly
    /// over the entries, whatever their number). Within a dispatch the
    /// card's threads still race; the turn makes sure that no window, and no
    /// stretch of a window's entries, is last every time.
    pub fn rotated(pieces: &[Piece], ranges: Vec<(u64, u64)>, turn: u64, cap: impl FnOnce(u64) -> u32) -> Set {
        let mut p: Vec<Piece> = pieces.iter().copied().filter(|p| p.from < p.to).collect();
        p.sort_unstable_by_key(|p| (p.mirror, p.from));
        let mut set = Set { ranges, ..Set::default() };
        // By window, rising: its entries (ids not given yet) and their tiles.
        type Windows = Vec<(u64, Vec<(Entry, u64)>)>;
        let mut windows: Windows = Vec::new();
        // The open entry: (piece it began with, blocks from, to).
        let mut open: Option<(Piece, u32, u32)> = None;
        let close = |set: &mut Set, windows: &mut Windows, (p, from, to): (Piece, u32, u32)| {
            let (window, base) = window_of(p.mirror);
            set.blocks += u64::from(to - from);
            let entry = (Entry { base, slot: p.slot, span: from | to << 16, id: 0 }, p.tile);
            match windows.last_mut() {
                Some((w, entries)) if *w == window => entries.push(entry),
                _ => windows.push((window, vec![entry])),
            }
        };
        for piece in p {
            assert!(piece.mirror.is_multiple_of(TILE) && u64::from(piece.to) <= TILE, "not a tile's piece: {piece:?}");
            assert!(piece.slot != NO_SLOT, "a piece with no slot");
            let (from, to) = (piece.from / BLOCK as u32, piece.to.div_ceil(BLOCK as u32));
            match &mut open {
                Some((o, _, end)) if o.mirror == piece.mirror && from <= *end => {
                    assert!(o.slot == piece.slot && o.tile == piece.tile, "one mirror tile, two tiles: {o:?} {piece:?}");
                    *end = (*end).max(to);
                }
                _ => {
                    if let Some(o) = open.take() {
                        close(&mut set, &mut windows, o);
                    }
                    open = Some((piece, from, to));
                }
            }
        }
        if let Some(o) = open {
            close(&mut set, &mut windows, o);
        }
        // The turn: which window first, and where each window's entries begin.
        let n = windows.len();
        let first_window = if n == 0 { 0 } else { (turn % n as u64) as usize };
        let spread = turn.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
        for k in 0..n {
            let (window, entries) = &windows[(first_window + k) % n];
            let count = entries.len();
            let start = ((spread * count as u64) >> 32) as usize;
            let first = set.entries.len() as u32;
            for j in 0..count {
                let (mut e, tile) = entries[(start + j) % count];
                e.id = set.entries.len() as u32;
                set.entries.push(e);
                set.tiles.push(tile);
            }
            set.dispatches.push(Dispatch { window: *window, first, count: count as u32 });
        }
        set.cap = cap(set.blocks);
        set
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Bytes of mirror compared.
    pub fn bytes(&self) -> u64 {
        self.blocks * BLOCK
    }

    /// Bytes one found block takes in the out buffer.
    pub fn found_bytes(&self) -> u64 {
        if self.pairs { PAIR } else { BLOCK }
    }

    /// Bytes of the set's out buffer ([`out_bytes`]; a find's blocks are
    /// pairs).
    pub fn out_len(&self) -> u64 {
        data_at(self.cap) + u64::from(self.cap) * self.found_bytes()
    }
}

/// Entries as the bytes the shader reads (little-endian dwords).
pub fn as_bytes(entries: &[Entry]) -> &[u8] {
    // SAFETY: `Entry` is four `u32`s with no padding; any bytes are valid `u8`s.
    unsafe { std::slice::from_raw_parts(entries.as_ptr().cast::<u8>(), std::mem::size_of_val(entries)) }
}

/// The dispatch for `count` entries: groups in x and y (z is 1). The shader
/// numbers its groups `y * x_groups + x`; those past `count` return.
pub fn groups(count: u32) -> (u32, u32) {
    if count <= ROW_GROUPS { (count, count.min(1)) } else { (ROW_GROUPS, count.div_ceil(ROW_GROUPS)) }
}

/// Where the found blocks' data begins in the out buffer of cap `cap` (on 16
/// bytes: the shader stores four dwords at a time).
pub fn data_at(cap: u32) -> u64 {
    HEADER + (u64::from(cap) * ID_BYTES).next_multiple_of(16)
}

/// Bytes of the out buffer for cap `cap`: what one compare copies to staging.
pub fn out_bytes(cap: u32) -> u64 {
    data_at(cap) + u64::from(cap) * BLOCK
}

/// The cap rule: `min(blocks compared, clamp(2 x the largest count found in
/// the last 64 harvests, 64, max))`: the fixed copy to staging is about
/// twice what is expected, and a quiet harvest's is small ([`CAP_MIN`]).
///
/// **After an overflow** ([`owes`](Self::owes)) the next cap is at least the
/// count the card reported for the compare that overflowed (within `max`):
/// the blocks it left are all still different in `R`, their ranges are
/// carried into the next set, and that set's compare takes everything left
/// in one go, not a cap at a time.
///
/// shortcut: the copy to staging is fixed by the cap, whatever is found, so
/// one burst makes every harvest of the next 64 copy twice its size; and a
/// find over the cap overflows: its results land a harvest later
/// (`narrow::land_set`; ledger: `Caps`).
#[derive(Debug)]
pub struct Caps {
    recent: VecDeque<u32>,
    max: u32,
    /// The count of a compare that overflowed, until the next cap is given.
    owed: u32,
}

impl Caps {
    /// `max`: the most the out buffer holds (at least [`CAP_MIN`]).
    pub fn new(max: u32) -> Caps {
        Caps { recent: VecDeque::with_capacity(HISTORY), max: max.max(CAP_MIN), owed: 0 }
    }

    /// The cap of the next compare, of `blocks` blocks (what an overflow
    /// owes is given once, to this one).
    pub fn cap(&mut self, blocks: u64) -> u32 {
        let largest = self.recent.iter().copied().max().unwrap_or(0);
        let owed = std::mem::take(&mut self.owed);
        let want = largest.saturating_mul(2).clamp(CAP_MIN, CAP_HISTORY_MAX).max(owed).min(self.max).max(CAP_MIN);
        blocks.min(u64::from(want)) as u32
    }

    /// The cap of the next **find** (merge mode), of `blocks` blocks on tiles whose last finds found
    /// `expect` blocks: half as much again and 64 more (so the copy to staging is about what is found, not
    /// twice the largest find of the last 64 harvests, and a quiet find copies 33 KB), at least what an
    /// overflow owes, at most `most` (a pair takes two blocks' room: half the out buffer's blocks).
    pub fn cap_sized(&mut self, blocks: u64, expect: u64, most: u32) -> u32 {
        let owed = u64::from(std::mem::take(&mut self.owed));
        let want = (expect + expect / 2 + u64::from(CAP_MIN)).max(owed).min(u64::from(most.min(self.max))).max(u64::from(CAP_MIN));
        blocks.min(want) as u32
    }

    /// A compare found `count` blocks (all of them, taken or not).
    pub fn saw(&mut self, count: u32) {
        if self.recent.len() == HISTORY {
            self.recent.pop_front();
        }
        self.recent.push_back(count);
    }

    /// The most the out buffer holds, in blocks.
    pub fn max(&self) -> u32 {
        self.max
    }

    /// A compare that found `count` blocks overflowed and its ranges are
    /// carried: the next cap is at least `count`.
    pub fn owes(&mut self, count: u32) {
        self.owed = self.owed.max(count);
    }
}

/// What [`decode`] read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Decoded {
    /// Blocks the card found different (all of them).
    pub count: u32,
    /// Of them, those whose bytes are in the buffer (at most the cap).
    pub taken: u32,
    /// Records that name no block of the set (never from a sound pass):
    /// skipped.
    pub bad: u32,
}

impl Decoded {
    /// More blocks differ than the buffer took: the rest stayed different in
    /// `R`; the set's ranges must be compared again.
    pub fn overflow(&self) -> bool {
        self.count > self.taken + self.bad
    }

    /// Blocks found and not taken (left different in `R`: a later compare
    /// finds them again).
    pub fn left(&self) -> u32 {
        self.count.saturating_sub(self.taken + self.bad)
    }
}

/// Reads the out buffer of `set`'s compare: `found(title address of the
/// block, its 256 bytes as the mirror held them)` for each block taken, in
/// the buffer's order (the card's threads fill it in any order).
///
/// A find's blocks ([`Set::pairs`]) are [`PAIR`] bytes: the mirror's 256,
/// then the base's.
pub fn decode<'a>(set: &Set, out: &'a [u8], mut found: impl FnMut(u64, &'a [u8])) -> Result<Decoded, String> {
    if (out.len() as u64) < set.out_len() {
        return Err(format!("an out buffer of {} bytes for cap {} (needs {})", out.len(), set.cap, set.out_len()));
    }
    let width = set.found_bytes();
    let dword = |at: u64| u32::from_le_bytes(out[at as usize..at as usize + 4].try_into().expect("4 bytes"));
    let count = dword(0);
    let records = count.min(set.cap);
    let data = data_at(set.cap);
    let mut d = Decoded { count, taken: 0, bad: 0 };
    for k in 0..u64::from(records) {
        let (id, block) = (dword(HEADER + k * ID_BYTES), dword(HEADER + k * ID_BYTES + 4));
        match set.entries.get(id as usize) {
            Some(e) if e.blocks().contains(&block) => {
                let at = (data + k * width) as usize;
                found(set.tiles[id as usize] + u64::from(block) * BLOCK, &out[at..at + width as usize]);
                d.taken += 1;
            }
            _ => d.bad += 1,
        }
    }
    Ok(d)
}

/// What the compare shader does, on the CPU: the native tests' card. `mirror`
/// and `twin` are the mirror and `R` from their first byte. Dispatches in the
/// set's order, each one's entries in order, blocks rising: the order least
/// kind to whoever comes last (the card's own order within a dispatch is any).
#[cfg(test)]
pub(crate) fn model(set: &Set, mirror: &[u8], twin: &mut [u8]) -> Vec<u8> {
    model_on(set, |m| &mirror[m as usize..(m + BLOCK) as usize], twin)
}

/// [`model`] on a mirror given block by block (`mirror(offset)`: the 256
/// bytes at that mirror offset), for mirrors of several windows.
#[cfg(test)]
pub(crate) fn model_on<'a>(set: &Set, mirror: impl Fn(u64) -> &'a [u8], twin: &mut [u8]) -> Vec<u8> {
    let mut out = vec![0u8; out_bytes(set.cap) as usize];
    let data = data_at(set.cap);
    let mut n = 0u32;
    for d in &set.dispatches {
        for e in &set.entries[d.first as usize..(d.first + d.count) as usize] {
            for block in e.blocks() {
                let m = mirror(d.window + u64::from(e.base) * 4 + u64::from(block) * BLOCK);
                let r = (u64::from(e.slot) * TILE + u64::from(block) * BLOCK) as usize;
                let b = BLOCK as usize;
                if m == &twin[r..r + b] {
                    continue;
                }
                let k = u64::from(n);
                n += 1;
                if k >= u64::from(set.cap) {
                    continue;
                }
                let id = (HEADER + k * ID_BYTES) as usize;
                out[id..id + 4].copy_from_slice(&e.id.to_le_bytes());
                out[id + 4..id + 8].copy_from_slice(&block.to_le_bytes());
                let at = (data + k * BLOCK) as usize;
                out[at..at + b].copy_from_slice(m);
                twin[r..r + b].copy_from_slice(m);
            }
        }
    }
    out[..4].copy_from_slice(&n.to_le_bytes());
    out
}

/// The mark of a found pair in the native tests' card (the shader's is two
/// 32-bit hashes of the same 512 bytes).
#[cfg(test)]
pub(crate) fn model_mark(new: &[u8], old: &[u8]) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325u64;
    for &b in new.iter().chain(old) {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3);
    }
    h | 1
}

/// What the find's shader does (merge mode), on the CPU: a block whose pair
/// (mirror bytes, base bytes) is not the one its mark stands for takes a
/// place in the out buffer; below the cap its pair is written and the mark
/// set. An equal pair's mark is 0, so an equal block is copied only while a
/// copy of a differing pair is still marked. The base is not written.
/// `marks`: by (slot, block); none stands for 0.
#[cfg(test)]
pub(crate) fn model_find(set: &Set, mirror: &[u8], twin: &[u8], marks: &mut std::collections::HashMap<(u32, u32), u64>) -> Vec<u8> {
    assert!(set.pairs);
    let mut out = vec![0u8; set.out_len() as usize];
    let data = data_at(set.cap);
    let mut n = 0u32;
    let b = BLOCK as usize;
    for d in &set.dispatches {
        for e in &set.entries[d.first as usize..(d.first + d.count) as usize] {
            for block in e.blocks() {
                let m = (d.window + u64::from(e.base) * 4 + u64::from(block) * BLOCK) as usize;
                let r = (u64::from(e.slot) * TILE + u64::from(block) * BLOCK) as usize;
                let (new, old) = (&mirror[m..m + b], &twin[r..r + b]);
                // The pair's mark as it is now (0: the two sides equal), against the pair last copied out
                // (none: 0).
                let mark = if new == old { 0 } else { model_mark(new, old) };
                if marks.get(&(e.slot, block)).copied().unwrap_or(0) == mark {
                    continue;
                }
                let k = u64::from(n);
                n += 1;
                if k >= u64::from(set.cap) {
                    continue;
                }
                let id = (HEADER + k * ID_BYTES) as usize;
                out[id..id + 4].copy_from_slice(&e.id.to_le_bytes());
                out[id + 4..id + 8].copy_from_slice(&block.to_le_bytes());
                let at = (data + k * PAIR) as usize;
                out[at..at + b].copy_from_slice(new);
                out[at + b..at + 2 * b].copy_from_slice(old);
                marks.insert((e.slot, block), mark);
            }
        }
    }
    out[..4].copy_from_slice(&n.to_le_bytes());
    out
}

#[cfg(windows)]
pub use card_side::Pass;

#[cfg(windows)]
mod card_side {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS;

    use super::super::card::{self, Card, R};
    use super::super::scatter;
    use super::super::TILE;
    use super::{BLOCK, CAP_MIN, ENTRY_BYTES, GROW_SLOTS, HEADER, Set, TABLE_BYTES, TILE_BLOCKS, WINDOW_TILES, data_at, groups, out_bytes};

    /// Root parameters: 0 the constants, 1 the entries (a root raw SRV at
    /// their card address), 2 the mirror window (the scatter pass's table
    /// view), 3 `R` and the out buffer (table views).
    ///
    /// Loads and stores of four dwords are at offsets on 16 bytes through
    /// views that begin on 16 bytes (digest section 11); everything else is
    /// one dword.
    const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), DescriptorTable(UAV(u0)), DescriptorTable(UAV(u1, numDescriptors=2))"
cbuffer Part : register(b0) { uint count; uint width; uint cap; uint data; };
ByteAddressBuffer entries : register(t0);
RWByteAddressBuffer window : register(u0);
RWByteAddressBuffer twin : register(u1);
RWByteAddressBuffer found : register(u2);
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 gid : SV_GroupID, uint3 tid : SV_GroupThreadID) {
    uint e = gid.y * width + gid.x;
    if (e >= count) return;
    uint base = entries.Load(e * 16u);
    uint slot = entries.Load(e * 16u + 4u);
    uint span = entries.Load(e * 16u + 8u);
    uint id = entries.Load(e * 16u + 12u);
    uint block = tid.x;
    if (block < (span & 0xFFFFu) || block >= (span >> 16)) return;
    uint m = (base << 2) + (block << 8);
    uint r = (slot << 16) + (block << 8);
    uint4 v[16];
    bool differs = false;
    uint k;
    for (k = 0u; k < 16u; k++) {
        v[k] = window.Load4(m + k * 16u);
        differs = differs || any(v[k] != twin.Load4(r + k * 16u));
    }
    if (!differs) return;
    uint n;
    found.InterlockedAdd(0u, 1u, n);
    if (n >= cap) return;
    found.Store(16u + n * 8u, id);
    found.Store(20u + n * 8u, block);
    uint d = data + (n << 8);
    for (k = 0u; k < 16u; k++) {
        found.Store4(d + k * 16u, v[k]);
        twin.Store4(r + k * 16u, v[k]);
    }
}
"#;

    /// The head every variant of the shader shares.
    const HEAD: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), DescriptorTable(UAV(u0)), DescriptorTable(UAV(u1, numDescriptors=2))"
cbuffer Part : register(b0) { uint count; uint width; uint cap; uint data; };
ByteAddressBuffer entries : register(t0);
RWByteAddressBuffer window : register(u0);
RWByteAddressBuffer twin : register(u1);
RWByteAddressBuffer found : register(u2);
"#;

    /// Variant 4: as [`SOURCE`], but `R`'s block is read first (16 loads),
    /// then the mirror's in a loop of its own.
    const SPLIT: &str = r#"
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 gid : SV_GroupID, uint3 tid : SV_GroupThreadID) {
    uint e = gid.y * width + gid.x;
    if (e >= count) return;
    uint base = entries.Load(e * 16u);
    uint slot = entries.Load(e * 16u + 4u);
    uint span = entries.Load(e * 16u + 8u);
    uint id = entries.Load(e * 16u + 12u);
    uint block = tid.x;
    if (block < (span & 0xFFFFu) || block >= (span >> 16)) return;
    uint m = (base << 2) + (block << 8);
    uint r = (slot << 16) + (block << 8);
    uint4 a[16];
    uint4 v[16];
    uint k;
    for (k = 0u; k < 16u; k++) a[k] = twin.Load4(r + k * 16u);
    uint4 acc = uint4(0u, 0u, 0u, 0u);
    for (k = 0u; k < 16u; k++) {
        v[k] = window.Load4(m + k * 16u);
        acc |= v[k] ^ a[k];
    }
    if (!any(acc != uint4(0u, 0u, 0u, 0u))) return;
    uint n;
    found.InterlockedAdd(0u, 1u, n);
    if (n >= cap) return;
    found.Store(16u + n * 8u, id);
    found.Store(20u + n * 8u, block);
    uint d = data + (n << 8);
    for (k = 0u; k < 16u; k++) {
        found.Store4(d + k * 16u, v[k]);
        twin.Store4(r + k * 16u, v[k]);
    }
}
"#;

    /// Variants 1 to 3: `GROUP_THREADS` threads a group, each over
    /// `THREAD_BLOCKS` blocks of the tile (their product is 256), in a loop. A block's 64 dwords are compared
    /// with no branch (the XORs of mirror and `R` OR-ed together, tested
    /// once) and nothing is kept: a block that differs is read from the
    /// mirror again for the out buffer and for `R` (nothing writes the
    /// mirror while the compare's list runs, so it reads the same bytes).
    const LOOPED: &str = r#"
[RootSignature(RS)]
[numthreads(GROUP_THREADS, 1, 1)]
void main(uint3 gid : SV_GroupID, uint3 tid : SV_GroupThreadID) {
    uint e = gid.y * width + gid.x;
    if (e >= count) return;
    uint base = entries.Load(e * 16u);
    uint slot = entries.Load(e * 16u + 4u);
    uint span = entries.Load(e * 16u + 8u);
    uint id = entries.Load(e * 16u + 12u);
    uint from = span & 0xFFFFu;
    uint to = span >> 16;
    uint j;
    [loop] for (j = 0u; j < THREAD_BLOCKS; j++) {
        uint block = tid.x * THREAD_BLOCKS + j;
        if (block >= from && block < to) {
            uint m = (base << 2) + (block << 8);
            uint r = (slot << 16) + (block << 8);
            uint4 acc = uint4(0u, 0u, 0u, 0u);
            uint k;
            for (k = 0u; k < 16u; k++) {
                acc |= window.Load4(m + k * 16u) ^ twin.Load4(r + k * 16u);
            }
            if (any(acc != uint4(0u, 0u, 0u, 0u))) {
                uint n;
                found.InterlockedAdd(0u, 1u, n);
                if (n < cap) {
                    found.Store(16u + n * 8u, id);
                    found.Store(20u + n * 8u, block);
                    uint d = data + (n << 8);
                    for (k = 0u; k < 16u; k++) {
                        uint4 v = window.Load4(m + k * 16u);
                        found.Store4(d + k * 16u, v);
                        twin.Store4(r + k * 16u, v);
                    }
                }
            }
        }
    }
}
"#;

    /// The shader's variants ([`Pass::set_variant`]), by number. All give
    /// the same out buffer and the same `R`; they differ in what a thread
    /// reads and keeps.
    const VARIANTS: [&str; 5] = [
        "0: a block a thread (256 threads a group), four-dword loads, the mirror's 64 dwords kept for the out buffer",
        "1: a block a thread (256), XORs OR-ed with no branch, nothing kept: a differing block is read again",
        "2: 1 KiB a thread (64 threads, 4 blocks each in a loop), XORs OR-ed, a differing block read again",
        "3: 4 KiB a thread (16 threads, 16 blocks each in a loop), XORs OR-ed, a differing block read again",
        "4: a block a thread (256), R's block read first, then the mirror's in its own loop, both kept",
    ];

    fn source(variant: usize) -> String {
        match variant {
            0 => SOURCE.to_string(),
            1 => format!("#define GROUP_THREADS 256\n#define THREAD_BLOCKS 1u\n{HEAD}{LOOPED}"),
            2 => format!("#define GROUP_THREADS 64\n#define THREAD_BLOCKS 4u\n{HEAD}{LOOPED}"),
            3 => format!("#define GROUP_THREADS 16\n#define THREAD_BLOCKS 16u\n{HEAD}{LOOPED}"),
            _ => format!("{HEAD}{SPLIT}"),
        }
    }

    /// The variant a pass starts with: `VICTORY_COMPARE_SHADER` (0 to 4),
    /// else 0 (the one the harness proof passed with first).
    ///
    /// shortcut: all five are compiled into the pass at init and kept until
    /// a run names the one to keep (ledger: `first_variant`).
    fn first_variant() -> usize {
        std::env::var("VICTORY_COMPARE_SHADER").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|&v| v < VARIANTS.len()).unwrap_or(0)
    }

    /// The compare on one mirror: `R`, the slot tables, the out buffer and
    /// the shader. Made once ([`Pass::new`]); it adds the `R` store to the
    /// scatter pass it is made on (`scatter::Pass::with_reference`).
    pub struct Pass {
        /// The mirror the compares read (named in the list's barriers).
        mirror: ID3D12Resource,
        twin: ID3D12Resource,
        tables: ID3D12Resource,
        found: ID3D12Resource,
        /// 64 KiB of `0xFF` (a window's table of "no slot"), then 16 zero
        /// bytes (the counter's start).
        init: ID3D12Resource,
        /// The list that set the tables, kept for as long as the queue may
        /// hold it.
        _first: (ID3D12CommandAllocator, ID3D12GraphicsCommandList),
        /// One pipeline a variant of the shader (or why it could not be
        /// made: only variant 0 must be), and the one dispatches use.
        pipelines: Vec<R<scatter::Pipeline>>,
        variant: std::sync::atomic::AtomicUsize,
        slots: u32,
        cap_max: u32,
        windows: u32,
        /// `R`'s card memory (C2: `R` is reserved; one heap a step) and the
        /// slots bound so far.
        bound: std::sync::Mutex<(Vec<ID3D12Heap>, u32)>,
        /// Merge mode's passes and buffers (`harvest::merge`), when the pass was made with them.
        merge: Option<Merge>,
    }

    /// Merge mode on a compare pass: the find, the merge and the ack, and the find's marks (card memory, 8
    /// bytes a block of `R`). The find's pairs go into the compare's out buffer on the card and are copied to
    /// staging by the same list, as a compare's blocks are. (As first built the shader stored them straight
    /// into PC memory, a custom heap: no copy, and exactly the found bytes crossed the bus; but those stores
    /// cost ~0.35 us of card time a block, 7.6 ms a frame at the house, runs mg-on1 / mg-on2. The copy is
    /// sized instead by what each tile's last find found: `Spine::compare_set`.)
    struct Merge {
        find: scatter::Pipeline,
        merge: scatter::Pipeline,
        ack: scatter::Pipeline,
        marks: ID3D12Resource,
    }

    /// The find (merge mode): a block is copied out as a pair (the mirror's 256 bytes, then the base's)
    /// whenever the pair is not the one last copied out for it. Its mark holds that pair's hash, or 0 for
    /// "the two sides equal" (and after an ack, a fill or a fetch). So a block that differs is copied once
    /// while neither side changes; and a block whose two sides are **equal again while a copy of it is
    /// still to land** is copied too: the card wrote back the value the base still holds (the ack of the
    /// write before is on its way), and without this copy that second write would never be seen (found by
    /// the audit: run mg-audit600). The base is not written. Root parameter 3: `R`, the out buffer (the compare's: counter, ids, then the pairs
    /// from `data`, 512 bytes each), the marks.
    const FIND: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), DescriptorTable(UAV(u0)), DescriptorTable(UAV(u1, numDescriptors=3))"
cbuffer Part : register(b0) { uint count; uint width; uint cap; uint data; };
ByteAddressBuffer entries : register(t0);
RWByteAddressBuffer window : register(u0);
RWByteAddressBuffer twin : register(u1);
RWByteAddressBuffer found : register(u2);
RWByteAddressBuffer marks : register(u3);
uint rotl(uint x, uint k) { return (x << k) | (x >> (32u - k)); }
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 gid : SV_GroupID, uint3 tid : SV_GroupThreadID) {
    uint e = gid.y * width + gid.x;
    if (e >= count) return;
    uint base = entries.Load(e * 16u);
    uint slot = entries.Load(e * 16u + 4u);
    uint span = entries.Load(e * 16u + 8u);
    uint id = entries.Load(e * 16u + 12u);
    uint block = tid.x;
    if (block < (span & 0xFFFFu) || block >= (span >> 16)) return;
    uint m = (base << 2) + (block << 8);
    uint r = (slot << 16) + (block << 8);
    uint4 v[16];
    uint4 a[16];
    uint4 acc = uint4(0u, 0u, 0u, 0u);
    uint k;
    for (k = 0u; k < 16u; k++) {
        a[k] = twin.Load4(r + k * 16u);
        v[k] = window.Load4(m + k * 16u);
        acc |= v[k] ^ a[k];
    }
    bool differs = any(acc != uint4(0u, 0u, 0u, 0u));
    uint mk = ((slot << 8) + block) << 3;
    uint m1 = marks.Load(mk);
    uint m2 = marks.Load(mk + 4u);
    // An equal pair with no mark: nothing was copied out that says otherwise (nearly every block).
    if (!differs && m1 == 0u && m2 == 0u) return;
    // The mark of the pair as it is now: its hash (never 0), or 0 for an equal pair.
    uint h1 = 0u;
    uint h2 = 0u;
    if (differs) {
        uint4 h = uint4(0x9E3779B1u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu);
        uint4 g = uint4(0x165667B1u, 0xD3A2646Cu, 0xFD7046C5u, 0xB55A4F09u);
        for (k = 0u; k < 16u; k++) {
            h = (h ^ v[k]) * 0x01000193u;
            h = (h << 13) | (h >> 19);
            h = (h + a[k]) * 0x9E3779B1u;
            h ^= h >> 15;
            g = (g + v[k]) * 0xC2B2AE35u;
            g ^= g >> 13;
            g = (g ^ a[k]) * 0x27D4EB2Fu;
            g = (g << 7) | (g >> 25);
        }
        h1 = (h.x * 0x85EBCA6Bu) ^ (rotl(h.y, 5u) * 0xC2B2AE35u) ^ (rotl(h.z, 11u) * 0x27D4EB2Fu) ^ (rotl(h.w, 17u) * 0x165667B1u);
        h1 ^= h1 >> 16;
        h1 *= 0x85EBCA6Bu;
        h1 ^= h1 >> 13;
        h1 |= 1u;
        h2 = (g.x * 0x9E3779B1u) ^ (rotl(g.y, 9u) * 0x85EBCA6Bu) ^ (rotl(g.z, 19u) * 0xC2B2AE35u) ^ (rotl(g.w, 27u) * 0x27D4EB2Fu);
        h2 ^= h2 >> 15;
        h2 *= 0xC2B2AE35u;
        h2 ^= h2 >> 16;
    }
    // The pair last copied out: nothing new.
    if (m1 == h1 && m2 == h2) return;
    uint n;
    found.InterlockedAdd(0u, 1u, n);
    if (n >= cap) return;
    found.Store(16u + n * 8u, id);
    found.Store(20u + n * 8u, block);
    uint d = data + (n << 9);
    for (k = 0u; k < 16u; k++) {
        found.Store4(d + k * 16u, v[k]);
        found.Store4(d + 256u + k * 16u, a[k]);
    }
    marks.Store(mk, h1);
    marks.Store(mk + 4u, h2);
}
"#;

    /// The find, coalesced (`VICTORY_FIND_SHADER=1`, the default): the same marks, pairs and out buffer as
    /// [`FIND`], with 16 threads a block. A group takes 16 blocks of an entry (the dispatch's z: which 16
    /// of the tile's 256); a thread loads one 16-byte piece of its block from the mirror and from the base,
    /// so a wave's loads lie side by side (the first form's thread loaded a whole block, 256 bytes from its
    /// neighbours', and kept 32 values). Whether a block differs is told through group memory; the block's
    /// first thread then does what [`FIND`]'s thread does (the same hash, text for text), reading the
    /// block again only for a block that differs or holds a mark: a few in ten thousand.
    const FIND16: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), DescriptorTable(UAV(u0)), DescriptorTable(UAV(u1, numDescriptors=3))"
cbuffer Part : register(b0) { uint count; uint width; uint cap; uint data; };
ByteAddressBuffer entries : register(t0);
RWByteAddressBuffer window : register(u0);
RWByteAddressBuffer twin : register(u1);
RWByteAddressBuffer found : register(u2);
RWByteAddressBuffer marks : register(u3);
groupshared uint differs_at[16];
uint rotl(uint x, uint k) { return (x << k) | (x >> (32u - k)); }
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 gid : SV_GroupID, uint3 tid : SV_GroupThreadID) {
    // (Every thread reaches both group barriers: no return before them.)
    uint e = gid.y * width + gid.x;
    uint base = 0u;
    uint slot = 0u;
    uint span = 0u;
    uint id = 0u;
    if (e < count) {
        base = entries.Load(e * 16u);
        slot = entries.Load(e * 16u + 4u);
        span = entries.Load(e * 16u + 8u);
        id = entries.Load(e * 16u + 12u);
    }
    uint from = span & 0xFFFFu;
    uint to = span >> 16;
    uint lb = tid.x >> 4;
    uint q = tid.x & 15u;
    uint block = gid.z * 16u + lb;
    bool inside = e < count && block >= from && block < to;
    uint m = (base << 2) + (block << 8);
    uint r = (slot << 16) + (block << 8);
    uint4 x = uint4(0u, 0u, 0u, 0u);
    if (inside) {
        x = twin.Load4(r + q * 16u) ^ window.Load4(m + q * 16u);
    }
    if (q == 0u) differs_at[lb] = 0u;
    GroupMemoryBarrierWithGroupSync();
    if (any(x != uint4(0u, 0u, 0u, 0u))) {
        uint was;
        InterlockedOr(differs_at[lb], 1u, was);
    }
    GroupMemoryBarrierWithGroupSync();
    if (q != 0u || !inside) return;
    bool differs = differs_at[lb] != 0u;
    uint mk = ((slot << 8) + block) << 3;
    uint m1 = marks.Load(mk);
    uint m2 = marks.Load(mk + 4u);
    // An equal pair with no mark: nothing was copied out that says otherwise (nearly every block).
    if (!differs && m1 == 0u && m2 == 0u) return;
    uint4 v[16];
    uint4 a[16];
    uint k;
    for (k = 0u; k < 16u; k++) {
        a[k] = twin.Load4(r + k * 16u);
        v[k] = window.Load4(m + k * 16u);
    }
    // The mark of the pair as it is now: its hash (never 0), or 0 for an equal pair.
    uint h1 = 0u;
    uint h2 = 0u;
    if (differs) {
        uint4 h = uint4(0x9E3779B1u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu);
        uint4 g = uint4(0x165667B1u, 0xD3A2646Cu, 0xFD7046C5u, 0xB55A4F09u);
        for (k = 0u; k < 16u; k++) {
            h = (h ^ v[k]) * 0x01000193u;
            h = (h << 13) | (h >> 19);
            h = (h + a[k]) * 0x9E3779B1u;
            h ^= h >> 15;
            g = (g + v[k]) * 0xC2B2AE35u;
            g ^= g >> 13;
            g = (g ^ a[k]) * 0x27D4EB2Fu;
            g = (g << 7) | (g >> 25);
        }
        h1 = (h.x * 0x85EBCA6Bu) ^ (rotl(h.y, 5u) * 0xC2B2AE35u) ^ (rotl(h.z, 11u) * 0x27D4EB2Fu) ^ (rotl(h.w, 17u) * 0x165667B1u);
        h1 ^= h1 >> 16;
        h1 *= 0x85EBCA6Bu;
        h1 ^= h1 >> 13;
        h1 |= 1u;
        h2 = (g.x * 0x9E3779B1u) ^ (rotl(g.y, 9u) * 0x85EBCA6Bu) ^ (rotl(g.z, 19u) * 0xC2B2AE35u) ^ (rotl(g.w, 27u) * 0x27D4EB2Fu);
        h2 ^= h2 >> 15;
        h2 *= 0xC2B2AE35u;
        h2 ^= h2 >> 16;
    }
    // The pair last copied out: nothing new.
    if (m1 == h1 && m2 == h2) return;
    uint n;
    found.InterlockedAdd(0u, 1u, n);
    if (n >= cap) return;
    found.Store(16u + n * 8u, id);
    found.Store(20u + n * 8u, block);
    uint d = data + (n << 9);
    for (k = 0u; k < 16u; k++) {
        found.Store4(d + k * 16u, v[k]);
        found.Store4(d + 256u + k * 16u, a[k]);
    }
    marks.Store(mk, h1);
    marks.Store(mk + 4u, h2);
}
"#;

    /// Which find shader runs: `VICTORY_FIND_SHADER` `0` the first form ([`FIND`], a block a thread),
    /// else the coalesced one ([`FIND16`]).
    fn find16() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("VICTORY_FIND_SHADER").map_or(true, |v| v.trim() != "0"))
    }

    /// The merge (merge mode): one group a 4 KiB part (an entry: the part's byte in the ring, in its
    /// mirror window, in `R`), a thread 64 bytes. Where a ring byte differs from the base's, the mirror
    /// and the base take it; a dword that is equal is not touched. Root parameters: 1 the entries, 2 the
    /// ring (root raw views at their card addresses), 3 the window, 4 `R`.
    const MERGE: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), SRV(t1), DescriptorTable(UAV(u0)), DescriptorTable(UAV(u1))"
cbuffer Part : register(b0) { uint count; uint width; };
ByteAddressBuffer entries : register(t0);
ByteAddressBuffer ring : register(t1);
RWByteAddressBuffer window : register(u0);
RWByteAddressBuffer twin : register(u1);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 gid : SV_GroupID, uint3 tid : SV_GroupThreadID) {
    uint e = gid.y * width + gid.x;
    if (e >= count) return;
    uint r = entries.Load(e * 16u) + (tid.x << 6);
    uint m = entries.Load(e * 16u + 4u) + (tid.x << 6);
    uint b = entries.Load(e * 16u + 8u) + (tid.x << 6);
    uint4 rv[4];
    uint4 bv[4];
    uint4 acc = uint4(0u, 0u, 0u, 0u);
    uint k;
    for (k = 0u; k < 4u; k++) {
        rv[k] = ring.Load4(r + k * 16u);
        bv[k] = twin.Load4(b + k * 16u);
        acc |= rv[k] ^ bv[k];
    }
    if (!any(acc != uint4(0u, 0u, 0u, 0u))) return;
    for (k = 0u; k < 4u; k++) {
        uint4 x = rv[k] ^ bv[k];
        uint c;
        for (c = 0u; c < 4u; c++) {
            if (x[c] != 0u) {
                uint nz = (((x[c] & 0x7F7F7F7Fu) + 0x7F7F7F7Fu) | x[c]) & 0x80808080u;
                uint bytes = (nz >> 7) * 0xFFu;
                uint at = k * 16u + c * 4u;
                uint v = rv[k][c];
                if (bytes != 0xFFFFFFFFu) {
                    v = (window.Load(m + at) & ~bytes) | (v & bytes);
                }
                window.Store(m + at, v);
                twin.Store(b + at, rv[k][c]);
            }
        }
    }
}
"#;

    /// The ack (merge mode): a record is three dwords (`harvest::merge::AckRecord`): the dword's index
    /// in `R` with a byte mask, the landed bytes, the bytes the base held as the landing knew them. A
    /// masked byte of `R` that still holds the old one takes the new one. One record a dword. The mark
    /// of the record's block is cleared, applied or not (every record of a block stores the same zeros):
    /// the pair it stood for has landed. Root parameter 2: `R`, the compare's out buffer (not used), the
    /// marks.
    const ACK: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), DescriptorTable(UAV(u0, numDescriptors=3))"
cbuffer Part : register(b0) { uint count; uint width; };
ByteAddressBuffer records : register(t0);
RWByteAddressBuffer twin : register(u0);
RWByteAddressBuffer spare : register(u1);
RWByteAddressBuffer marks : register(u2);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint i = id.y * width + id.x;
    if (i >= count) return;
    uint key = records.Load(i * 12u);
    uint nw = records.Load(i * 12u + 4u);
    uint od = records.Load(i * 12u + 8u);
    uint at = (key & 0x0FFFFFFFu) << 2;
    uint m = key >> 28;
    uint bytes = (m & 1u) * 0x000000FFu + ((m >> 1) & 1u) * 0x0000FF00u
               + ((m >> 2) & 1u) * 0x00FF0000u + ((m >> 3) & 1u) * 0xFF000000u;
    uint b = twin.Load(at);
    uint x = b ^ od;
    uint nz = (((x & 0x7F7F7F7Fu) + 0x7F7F7F7Fu) | x) & 0x80808080u;
    uint take = bytes & ~((nz >> 7) * 0xFFu);
    if (take != 0u) {
        twin.Store(at, (b & ~take) | (nw & take));
    }
    uint mk = ((key & 0x0FFFFFFFu) >> 6) << 3;
    marks.Store(mk, 0u);
    marks.Store(mk + 4u, 0u);
}
"#;

    // SAFETY: D3D12 objects are free-threaded.
    unsafe impl Send for Pass {}
    // SAFETY: as above.
    unsafe impl Sync for Pass {}

    fn err(e: windows::core::Error) -> String {
        format!("{e}")
    }

    /// A card heap of `tiles` 64 KiB tiles for `R`.
    fn make_heap(device: &ID3D12Device, tiles: u32) -> R<ID3D12Heap> {
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: a valid description; out pointer.
        unsafe {
            device.CreateHeap(
                &D3D12_HEAP_DESC {
                    SizeInBytes: u64::from(tiles) * TILE,
                    Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    Alignment: TILE,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                },
                &mut heap,
            )
        }
        .map_err(err)?;
        heap.ok_or_else(|| "no heap".to_string())
    }

    /// Maps tiles `[first, first + count)` of `r` onto `heap` from its start.
    fn map_tiles(queue: &ID3D12CommandQueue, r: &ID3D12Resource, heap: &ID3D12Heap, first: u32, count: u32) {
        let coord = D3D12_TILED_RESOURCE_COORDINATE { X: first, Y: 0, Z: 0, Subresource: 0 };
        let size = D3D12_TILE_REGION_SIZE { NumTiles: count, ..Default::default() };
        let (flag, start) = (D3D12_TILE_RANGE_FLAG_NONE, 0u32);
        // SAFETY: one region and one range, living through the call.
        unsafe { queue.UpdateTileMappings(r, 1, Some(&coord), Some(&size), heap, 1, Some(&flag), Some(&start), Some(&count), D3D12_TILE_MAPPING_FLAG_NONE) };
    }

    fn raw_uav(bytes: u64) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
        D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: (bytes / 4) as u32, Flags: D3D12_BUFFER_UAV_FLAG_RAW, ..Default::default() },
            },
        }
    }

    impl Pass {
        /// Makes `R` (`ref_bytes`, at most 1 GiB, in whole tiles), the slot
        /// tables (every entry "no slot": a list sent on the card's queue
        /// now, ahead of every list that reads them), the out buffer (for at
        /// most `cap_max` found blocks) and the shader, and gives `scatter`
        /// its `R` store. `scatter` must be the pass whose window views the
        /// compares and the sync lists use. An error leaves the caller with
        /// the whole-range readback and `scatter` as it was; nothing has
        /// been sent to the queue then.
        ///
        /// `merge`: with merge mode's passes (`harvest::merge`: the find, the merge, the ack) and the
        /// find's marks. A find's pairs take twice a block's room in the out buffer, so its cap is at most
        /// half of `cap_max` ([`pair_cap_max`](Self::pair_cap_max)).
        pub fn new(card: &Card, scatter: &scatter::Pass, ref_bytes: u64, cap_max: u32, merge: bool) -> R<Pass> {
            let device = card.device().clone();
            let device = &device;
            let slots = (ref_bytes.min(1 << 30) / TILE) as u32;
            if slots == 0 || cap_max < CAP_MIN {
                return Err(format!("a reference of {ref_bytes} bytes, a cap of {cap_max}"));
            }
            let windows = scatter.window_count();
            let uav = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
            let (table_bytes, found_bytes) = (u64::from(windows) * TABLE_BYTES, out_bytes(cap_max).next_multiple_of(TILE));
            // `R` is reserved (C2): card memory goes under it a step at a
            // time as slots are handed out (`Slots::grow`); the first step
            // is bound below, before anything is sent.
            // If the host refuses a reserved buffer or its first heap, `R` is
            // committed whole as before C2 (said loudly).
            let reserved = (|| -> R<(ID3D12Resource, ID3D12Heap)> {
                let mut r: Option<ID3D12Resource> = None;
                // SAFETY: a valid description; out pointer.
                unsafe {
                    device.CreateReservedResource(
                        &card::buffer_desc(u64::from(slots) * TILE, uav, D3D12_TEXTURE_LAYOUT_ROW_MAJOR),
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut r,
                    )
                }
                .map_err(|e| format!("the reference buffer ({} MiB, reserved): {e}", (u64::from(slots) * TILE) >> 20))?;
                let r = r.ok_or("no reference buffer")?;
                let heap = make_heap(device, slots.min(GROW_SLOTS)).map_err(|e| format!("the reference's first {} MiB: {e}", (u64::from(slots.min(GROW_SLOTS)) * TILE) >> 20))?;
                Ok((r, heap))
            })();
            let (twin, first_heap) = match reserved {
                Ok((r, heap)) => (r, Some(heap)),
                Err(e) => {
                    tracing::error!(error = e, "mirror: the compare's reference cannot be reserved: it is COMMITTED WHOLE ({} MiB of card memory, as before C2)", (u64::from(slots) * TILE) >> 20);
                    let r = card::committed_with(device, D3D12_HEAP_TYPE_DEFAULT, u64::from(slots) * TILE, uav, D3D12_RESOURCE_STATE_COMMON)
                        .map_err(|e| format!("the reference buffer ({} MiB): {e}", (u64::from(slots) * TILE) >> 20))?;
                    (r, None)
                }
            };
            let tables = card::committed_with(device, D3D12_HEAP_TYPE_DEFAULT, table_bytes, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON)
                .map_err(|e| format!("the slot tables: {e}"))?;
            let found = card::committed_with(device, D3D12_HEAP_TYPE_DEFAULT, found_bytes, uav, D3D12_RESOURCE_STATE_COMMON)
                .map_err(|e| format!("the out buffer: {e}"))?;
            let init = card::committed_with(device, D3D12_HEAP_TYPE_UPLOAD, 2 * TABLE_BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ)
                .map_err(|e| format!("the init buffer: {e}"))?;
            // SAFETY: a mappable buffer of 2 x 64 KiB, written whole, then left alone.
            unsafe {
                let mut p = std::ptr::null_mut();
                init.Map(0, None, Some(&mut p)).map_err(err)?;
                std::ptr::write_bytes(p.cast::<u8>(), 0xFF, TABLE_BYTES as usize);
                std::ptr::write_bytes(p.cast::<u8>().add(TABLE_BYTES as usize), 0, TABLE_BYTES as usize);
                init.Unmap(0, None);
            }
            // The views, in the scatter pass's heap (one heap a list).
            let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: (table_bytes / 4) as u32, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW },
                },
            };
            // SAFETY: valid descriptions; the slots are the heap's extra ones.
            unsafe {
                device.CreateShaderResourceView(&tables, Some(&srv), scatter.extra_cpu(scatter::EXTRA_TABLES));
                device.CreateUnorderedAccessView(&twin, None, Some(&raw_uav(u64::from(slots) * TILE)), scatter.extra_cpu(scatter::EXTRA_TWIN));
                device.CreateUnorderedAccessView(&found, None, Some(&raw_uav(found_bytes)), scatter.extra_cpu(scatter::EXTRA_FOUND));
            }
            // Every table entry "no slot", before anything reads one.
            // SAFETY: valid arguments; out objects.
            let alloc: ID3D12CommandAllocator = unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.map_err(err)?;
            // SAFETY: as above.
            let list: ID3D12GraphicsCommandList = unsafe { device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }.map_err(err)?;
            let recorded = (|| {
                card::before_copy(&list, &tables)?;
                for w in 0..u64::from(windows) {
                    // SAFETY: inside both buffers.
                    unsafe { list.CopyBufferRegion(&tables, w * TABLE_BYTES, &init, 0, TABLE_BYTES) };
                }
                card::after_copy(&list, &tables)
            })();
            // SAFETY: the list is open; closed whatever was recorded.
            let closed = unsafe { list.Close() }.map_err(err);
            recorded?;
            closed?;
            // Variant 0 must be there; another that cannot be made is said
            // and left out (`set_variant` refuses it).
            let mut pipelines = vec![Ok(scatter::compile(device, &source(0), "compare")?)];
            for v in 1..VARIANTS.len() {
                let made = scatter::compile(device, &source(v), &format!("compare (variant {v})"));
                if let Err(e) = &made {
                    tracing::error!(variant = v, error = e, "mirror: a variant of the compare's shader could not be made");
                }
                pipelines.push(made);
            }
            // Merge mode's passes and buffers (they can fail: before the list is sent).
            let merge = if merge {
                let marks_bytes = u64::from(slots) * u64::from(TILE_BLOCKS) * 8;
                let marks = card::committed_with(device, D3D12_HEAP_TYPE_DEFAULT, marks_bytes, uav, D3D12_RESOURCE_STATE_COMMON).map_err(|e| format!("the find's marks: {e}"))?;
                // SAFETY: a valid description; the slot is one of the heap's extra ones.
                unsafe { device.CreateUnorderedAccessView(&marks, None, Some(&raw_uav(marks_bytes)), scatter.extra_cpu(scatter::EXTRA_MARKS)) };
                let find = if find16() { scatter::compile(device, FIND16, "find16")? } else { scatter::compile(device, FIND, "find")? };
                tracing::info!(coalesced = find16(), "compare: the find's shader (VICTORY_FIND_SHADER)");
                Some(Merge { find, merge: scatter::compile(device, MERGE, "merge")?, ack: scatter::compile(device, ACK, "ack")?, marks })
            } else {
                None
            };
            // Everything that can fail comes before the list is sent: an
            // error return after it would drop the list, its allocator and
            // the buffers it copies between while the queue may still hold
            // them (review of step 2). From the send on nothing fails, and
            // all of them live in the pass (for the life of the process:
            // the pass is never dropped once made).
            let with_reference = scatter.reference_pipeline(device)?;
            {
                use windows::core::Interface;
                let l: ID3D12CommandList = list.cast().map_err(err)?;
                // `R`'s first step, ahead of every list that writes it.
                if let Some(heap) = &first_heap {
                    map_tiles(card.queue(), &twin, heap, 0, slots.min(GROW_SLOTS));
                }
                // SAFETY: a closed list of this device; it and its allocator live in the pass.
                unsafe { card.queue().ExecuteCommandLists(&[Some(l)]) };
            }
            // Last: from here on the scatter's dispatches look the slot up.
            scatter.with_reference(with_reference);
            let first = first_variant();
            let variant = std::sync::atomic::AtomicUsize::new(if pipelines[first].is_ok() { first } else { 0 });
            // Committed whole: every slot is bound from the start.
            let bound = std::sync::Mutex::new(match first_heap {
                Some(heap) => (vec![heap], slots.min(GROW_SLOTS)),
                None => (Vec::new(), slots),
            });
            Ok(Pass { mirror: card.mirror.clone(), twin, tables, found, init, _first: (alloc, list), pipelines, variant, slots, cap_max, windows, bound, merge })
        }

        /// Binds card memory under slots `[from, to)` of `R` (one heap of
        /// `device`, one tile-mapping call on `queue`, ordered before every list sent
        /// after it): the bound mark reached, `from` if the heap could not
        /// be made (said once). A step already bound (`from` below the mark)
        /// binds only what is new.
        pub fn bind_reference(&self, device: &ID3D12Device, queue: &ID3D12CommandQueue, from: u32, to: u32) -> u32 {
            let mut b = self.bound.lock().unwrap_or_else(|e| e.into_inner());
            let to = to.min(self.slots);
            let from = from.max(b.1);
            if to <= from {
                return b.1;
            }
            match make_heap(device, to - from) {
                Ok(heap) => {
                    map_tiles(queue, &self.twin, &heap, from, to - from);
                    b.0.push(heap);
                    b.1 = to;
                    tracing::info!(target: "memory", bound_mib = (u64::from(to) * TILE) >> 20, of_mib = (u64::from(self.slots) * TILE) >> 20, "mirror: the compare's reference grew");
                    to
                }
                Err(e) => {
                    static SAID: std::sync::Once = std::sync::Once::new();
                    SAID.call_once(|| tracing::error!(error = e, bound_mib = (u64::from(b.1) * TILE) >> 20, "mirror: THE COMPARE'S REFERENCE COULD NOT GROW: no slot past its bound card memory is handed out (those tiles are read back whole)"));
                    b.1
                }
            }
        }

        /// The shader's variants, by number: what each reads.
        pub fn variants() -> &'static [&'static str] {
            &VARIANTS
        }

        /// The variant dispatches recorded from now on run.
        pub fn variant(&self) -> usize {
            self.variant.load(std::sync::atomic::Ordering::Relaxed)
        }

        /// Chooses the variant (the harness, to time them side by side).
        /// `Err`: that variant could not be made (why); the pass stays on
        /// the one it has.
        pub fn set_variant(&self, variant: usize) -> R<()> {
            match self.pipelines.get(variant) {
                Some(Ok(_)) => {
                    self.variant.store(variant, std::sync::atomic::Ordering::Relaxed);
                    Ok(())
                }
                Some(Err(e)) => Err(e.clone()),
                None => Err(format!("no variant {variant}")),
            }
        }

        /// Slots of `R`.
        pub fn slots(&self) -> u32 {
            self.slots
        }

        /// The most found blocks a compare may ask for ([`Set::cap`]).
        pub fn cap_max(&self) -> u32 {
            self.cap_max
        }

        /// Card memory the pass holds beside the mirror, in bytes: `R`, the
        /// slot tables, the out buffer (all three committed in the default
        /// heap for the life of the process).
        ///
        /// In merge mode the out buffer's figure holds the find's marks too.
        pub fn card_bytes(&self) -> [u64; 3] {
            let bound = self.bound.lock().unwrap_or_else(|e| e.into_inner()).1;
            let marks = if self.merge.is_some() { u64::from(self.slots) * u64::from(TILE_BLOCKS) * 8 } else { 0 };
            [u64::from(bound) * TILE, u64::from(self.windows) * TABLE_BYTES, out_bytes(self.cap_max).next_multiple_of(TILE) + marks]
        }

        /// Whether the pass was made with merge mode's passes.
        pub fn merges(&self) -> bool {
            self.merge.is_some()
        }

        /// The most pairs a find's out buffer takes (a pair is two blocks).
        pub fn pair_cap_max(&self) -> u32 {
            self.cap_max / 2
        }

        /// Opens a find in a list: as a compare ([`before`](Self::before): the counter zeroed, the mirror
        /// and `R` the shader's), and the marks the shader's too.
        pub fn find_before(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            let m = self.merge.as_ref().ok_or("no merge mode on this pass")?;
            self.before(l)?;
            card::barrier(l, &m.marks, (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_COMPUTE_SHADING), (D3D12_BARRIER_ACCESS_COMMON, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS))
        }

        /// Records `set`'s find (one dispatch a window, a barrier between two: they share the counter).
        /// As [`record`](Self::record) otherwise; between [`find_before`](Self::find_before) and
        /// [`find_after`](Self::find_after).
        pub fn record_find(&self, l: &ID3D12GraphicsCommandList, scatter: &scatter::Pass, entries: u64, set: &Set) -> R<()> {
            let m = self.merge.as_ref().ok_or("no merge mode on this pass")?;
            if !set.pairs || set.cap > self.pair_cap_max() || !entries.is_multiple_of(16) || set.out_len() > out_bytes(self.cap_max) {
                return Err(format!("a find with cap {} (most {}), or entries off 16 bytes", set.cap, self.pair_cap_max()));
            }
            for e in &set.entries {
                let b = e.blocks();
                if e.slot >= self.slots || b.end > TILE_BLOCKS || b.start >= b.end || u64::from(e.base) + TILE / 4 > WINDOW_TILES * TILE / 4 {
                    return Err(format!("a find entry outside its buffers: {e:?}"));
                }
            }
            if set.dispatches.iter().any(|d| d.window / scatter::WINDOW >= u64::from(self.windows) || !d.window.is_multiple_of(scatter::WINDOW)) {
                return Err("a find dispatch for no window".into());
            }
            let mut first = true;
            for d in &set.dispatches {
                if d.count == 0 {
                    continue;
                }
                if !std::mem::take(&mut first) {
                    let again = (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_COMPUTE_SHADING);
                    let stores = (D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS);
                    card::barrier(l, &self.found, again, stores)?;
                }
                let (x, y) = groups(d.count);
                let constants = [d.count, x, set.cap, data_at(set.cap) as u32];
                let window = scatter.window_gpu(d.window);
                // SAFETY: live objects; the constants are copied at record time; the entries lie in a buffer
                // the caller keeps until the list ran.
                unsafe {
                    l.SetDescriptorHeaps(&[Some(scatter.heap().clone())]);
                    l.SetComputeRootSignature(&m.find.root);
                    l.SetPipelineState(&m.find.pso);
                    l.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                    l.SetComputeRootShaderResourceView(1, entries + u64::from(d.first) * ENTRY_BYTES);
                    l.SetComputeRootDescriptorTable(2, window);
                    l.SetComputeRootDescriptorTable(3, scatter.extra_gpu(scatter::EXTRA_TWIN));
                    // (The coalesced shader: a group a 16 blocks of an entry, the tile's 256 in z.)
                    l.Dispatch(x, y, if find16() { TILE_BLOCKS / 16 } else { 1 });
                }
            }
            Ok(())
        }

        /// Closes a find's dispatches: as a compare's ([`after_compares`](Self::after_compares): then the
        /// copies to staging, [`copy_out_len`](Self::copy_out_len) and the caller's, closed by
        /// [`after`](Self::after)); the marks are done with.
        pub fn find_after(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            let m = self.merge.as_ref().ok_or("no merge mode on this pass")?;
            self.after_compares(l)?;
            card::barrier(l, &m.marks, (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_ALL), (D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_COMMON))
        }

        /// Records the copy of the first `len` bytes of the out buffer (a find's: `Set::out_len`) to byte
        /// `at` of `staging`.
        pub fn copy_out_len(&self, l: &ID3D12GraphicsCommandList, staging: &ID3D12Resource, at: u64, len: u64) {
            // SAFETY: inside the out buffer (the length is clamped to it); the caller's staging holds `len` from `at`.
            unsafe { l.CopyBufferRegion(staging, at, &self.found, 0, len.min(out_bytes(self.cap_max))) };
        }

        /// Clears the marks of slots `slots` (a whole fill of each rides this list, or a fetch copies the
        /// mirror into it: the base is set with no landing, so what the find copied out before says
        /// nothing any more). Barriers of its own on the marks; nothing else of the list touches them at
        /// that point. Nothing with no merge mode.
        pub fn clear_marks(&self, l: &ID3D12GraphicsCommandList, slots: impl Iterator<Item = u32>) -> R<()> {
            let Some(m) = self.merge.as_ref() else { return Ok(()) };
            let mut slots = slots.filter(|&s| s < self.slots).peekable();
            if slots.peek().is_none() {
                return Ok(());
            }
            let bytes = u64::from(TILE_BLOCKS) * 8;
            card::before_copy(l, &m.marks)?;
            for slot in slots {
                // SAFETY: inside both buffers (the init buffer's second 64 KiB is zeros; a slot's marks are 2 KiB).
                unsafe { l.CopyBufferRegion(&m.marks, u64::from(slot) * bytes, &self.init, TABLE_BYTES, bytes) };
            }
            card::after_copy(l, &m.marks)
        }

        /// Records a sync list's acks: `count` records read at card address `records` (a multiple of 4),
        /// stored into `R` where it still holds what the landing knew. With `R` as the shader's (the sync
        /// list's compute barrier); one record a dword.
        pub fn record_acks(&self, l: &ID3D12GraphicsCommandList, scatter: &scatter::Pass, records: u64, count: u32) -> R<()> {
            let m = self.merge.as_ref().ok_or("no merge mode on this pass")?;
            if count == 0 {
                return Ok(());
            }
            let (x, y) = scatter::groups(count);
            let constants = [count, x * scatter::THREADS];
            // (The marks are the shader's for this dispatch alone.)
            card::barrier(
                l,
                &m.marks,
                (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_COMPUTE_SHADING),
                (D3D12_BARRIER_ACCESS_COMMON, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS),
            )?;
            // SAFETY: live objects; the constants are copied at record time; the records lie in the ring
            // until the list ran.
            unsafe {
                l.SetDescriptorHeaps(&[Some(scatter.heap().clone())]);
                l.SetComputeRootSignature(&m.ack.root);
                l.SetPipelineState(&m.ack.pso);
                l.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                l.SetComputeRootShaderResourceView(1, records);
                l.SetComputeRootDescriptorTable(2, scatter.extra_gpu(scatter::EXTRA_TWIN));
                l.Dispatch(x, y, 1);
            }
            card::barrier(
                l,
                &m.marks,
                (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_ALL),
                (D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_COMMON),
            )
        }

        /// A barrier on `R` between the acks and the merges of one list (they load and store the same
        /// dwords).
        pub fn between_acks_and_merges(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            let again = (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_COMPUTE_SHADING);
            card::barrier(l, &self.twin, again, (D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS))
        }

        /// Records a sync list's merge for one mirror window: `count` entries (one a 4 KiB part) read at
        /// card address `entries`, the parts' bytes read from the ring at card address `ring` (its first
        /// byte). With the mirror and `R` as the shader's.
        pub fn record_merge(&self, l: &ID3D12GraphicsCommandList, scatter: &scatter::Pass, window: u64, entries: u64, ring: u64, count: u32) -> R<()> {
            let m = self.merge.as_ref().ok_or("no merge mode on this pass")?;
            if count == 0 {
                return Ok(());
            }
            if window / scatter::WINDOW >= u64::from(self.windows) || !window.is_multiple_of(scatter::WINDOW) || !entries.is_multiple_of(16) {
                return Err("a merge for no window, or entries off 16 bytes".into());
            }
            let (x, y) = groups(count);
            let constants = [count, x];
            let view = scatter.window_gpu(window);
            // SAFETY: as `record_acks`.
            unsafe {
                l.SetDescriptorHeaps(&[Some(scatter.heap().clone())]);
                l.SetComputeRootSignature(&m.merge.root);
                l.SetPipelineState(&m.merge.pso);
                l.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                l.SetComputeRootShaderResourceView(1, entries);
                l.SetComputeRootShaderResourceView(2, ring);
                l.SetComputeRootDescriptorTable(3, view);
                l.SetComputeRootDescriptorTable(4, scatter.extra_gpu(scatter::EXTRA_TWIN));
                l.Dispatch(x, y, 1);
            }
            Ok(())
        }

        /// `R` (slot `s` at byte `s * 64 KiB`): the destination of the sync
        /// lists' second copies.
        pub fn reference(&self) -> &ID3D12Resource {
            &self.twin
        }

        /// The slot tables: window `w`'s at byte `w * 64 KiB`, one `u32` a
        /// tile of the window (its slot, or [`super::NO_SLOT`]).
        pub fn tables(&self) -> &ID3D12Resource {
            &self.tables
        }

        /// The byte of the slot tables that holds the entry of the mirror
        /// tile at `mirror`.
        pub fn table_at(mirror: u64) -> u64 {
            mirror / TILE * 4
        }

        /// Whether a copy of `len` bytes to byte `at` of `R` (`table`: of the
        /// slot tables) stays inside it.
        pub fn inside(&self, table: bool, at: u64, len: u64) -> bool {
            let size = if table { u64::from(self.windows) * TABLE_BYTES } else { u64::from(self.slots) * TILE };
            super::super::inside(at, len, size)
        }

        /// Opens the compare in a list: all earlier work, then the counter
        /// set to zero, then the dispatches.
        ///
        /// **Every buffer the list touches is named** (review of step 2;
        /// `card::barriers`: one call a step). The out buffer: copy
        /// destination (its counter), the shader's, copy source, common. The
        /// mirror: the shader's from here (the dispatches read it through
        /// the windows' views, which are unordered-access views, after all
        /// earlier work: the batches whose results they look for), copy
        /// source after the dispatches (the whole ranges read back beside
        /// the compare), common at the end. `R`: the shader's from here
        /// (loaded, and stored where a block is taken), common after the
        /// dispatches. The slot tables are not touched by a compare.
        pub fn before(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            let shader = (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_COMPUTE_SHADING);
            let stores = (D3D12_BARRIER_ACCESS_COMMON, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS);
            card::barriers(
                l,
                &[
                    (&self.found, (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_COPY), (D3D12_BARRIER_ACCESS_COMMON, D3D12_BARRIER_ACCESS_COPY_DEST)),
                    (&self.mirror, shader, stores),
                    (&self.twin, shader, stores),
                ],
            )?;
            // SAFETY: inside both buffers.
            unsafe { l.CopyBufferRegion(&self.found, 0, &self.init, TABLE_BYTES, HEADER) };
            card::barrier(
                l,
                &self.found,
                (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_COMPUTE_SHADING),
                (D3D12_BARRIER_ACCESS_COPY_DEST, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS),
            )
        }

        /// Records `set`'s dispatches (one a window, a barrier between two:
        /// they share the counter). Its entries are read at card address
        /// `entries` (on 16 bytes: `as_bytes(&set.entries)`, kept until the
        /// list ran). Between [`before`](Self::before) and
        /// [`after_compares`](Self::after_compares). A set the pass cannot
        /// take (a slot or a window outside its buffers, a cap over its out
        /// buffer) is refused whole, nothing recorded.
        pub fn record(&self, l: &ID3D12GraphicsCommandList, scatter: &scatter::Pass, entries: u64, set: &Set) -> R<()> {
            if set.cap > self.cap_max || !entries.is_multiple_of(16) {
                return Err(format!("a compare with cap {} (most {}) or entries off 16 bytes", set.cap, self.cap_max));
            }
            for e in &set.entries {
                let b = e.blocks();
                if e.slot >= self.slots || b.end > TILE_BLOCKS || b.start >= b.end || u64::from(e.base) + TILE / 4 > WINDOW_TILES * TILE / 4 {
                    return Err(format!("a compare entry outside its buffers: {e:?}"));
                }
            }
            if set.dispatches.iter().any(|d| d.window / scatter::WINDOW >= u64::from(self.windows) || !d.window.is_multiple_of(scatter::WINDOW)) {
                return Err("a compare dispatch for no window".into());
            }
            let pipeline = self.pipelines[self.variant()].as_ref().map_err(|e| e.clone())?;
            let mut first = true;
            for d in &set.dispatches {
                if d.count == 0 {
                    continue;
                }
                if !std::mem::take(&mut first) {
                    card::barrier(
                        l,
                        &self.found,
                        (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_COMPUTE_SHADING),
                        (D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS),
                    )?;
                }
                let (x, y) = groups(d.count);
                let constants = [d.count, x, set.cap, data_at(set.cap) as u32];
                let window = scatter.window_gpu(d.window);
                // SAFETY: live objects; the constants are copied at record
                // time; the entries lie in a buffer the caller keeps until
                // the list ran.
                unsafe {
                    l.SetDescriptorHeaps(&[Some(scatter.heap().clone())]);
                    l.SetComputeRootSignature(&pipeline.root);
                    l.SetPipelineState(&pipeline.pso);
                    l.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                    l.SetComputeRootShaderResourceView(1, entries + u64::from(d.first) * ENTRY_BYTES);
                    l.SetComputeRootDescriptorTable(2, window);
                    l.SetComputeRootDescriptorTable(3, scatter.extra_gpu(scatter::EXTRA_TWIN));
                    l.Dispatch(x, y, 1);
                }
            }
            Ok(())
        }

        /// Closes the dispatches: the compares, then copies (the out buffer
        /// to staging; the caller's other copies, out of the mirror). `R` is
        /// done with: all later work.
        pub fn after_compares(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            let copies = (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_COPY);
            let source = (D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_COPY_SOURCE);
            card::barriers(
                l,
                &[
                    (&self.found, copies, source),
                    (&self.mirror, copies, source),
                    (&self.twin, (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_ALL), (D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_COMMON)),
                ],
            )
        }

        /// Records the copy of the out buffer of a compare of cap `cap`
        /// ([`out_bytes`]) to byte `at` of `staging`.
        pub fn copy_out(&self, l: &ID3D12GraphicsCommandList, staging: &ID3D12Resource, at: u64, cap: u32) {
            debug_assert!(cap <= self.cap_max && BLOCK == 256);
            // SAFETY: inside the out buffer (cap at most its own); the caller's staging holds `out_bytes(cap)` from `at`.
            unsafe { l.CopyBufferRegion(staging, at, &self.found, 0, out_bytes(cap.min(self.cap_max))) };
        }

        /// Closes the list's copies: then all later work.
        pub fn after(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            let (later, common) = ((D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_ALL), (D3D12_BARRIER_ACCESS_COPY_SOURCE, D3D12_BARRIER_ACCESS_COMMON));
            card::barriers(l, &[(&self.found, later, common), (&self.mirror, later, common)])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(tile: u64, mirror: u64, slot: u32, from: u32, to: u32) -> Piece {
        Piece { tile, mirror, slot, from, to }
    }

    #[test]
    fn slots_are_handed_out_in_order_until_the_reference_is_full() {
        let mut s = Slots::new(3 * TILE + 100);
        assert_eq!(s.count(), 3);
        assert_eq!([s.take(), s.take(), s.take(), s.take()], [Some(0), Some(1), Some(2), None]);
        assert_eq!(s.used(), 3);
        assert_eq!(Slots::new(0).take(), None);
    }

    #[test]
    fn the_reference_is_bound_ahead_of_the_slots_handed_out() {
        // 1 GiB: 16,384 slots, the first 1,024 bound.
        let mut s = Slots::new(1 << 30);
        assert_eq!((s.count(), s.bound()), (16_384, GROW_SLOTS));
        let mut calls = Vec::new();
        for _ in 0..3000 {
            let t = s.take().unwrap();
            s.grow(t, |from, to| {
                calls.push((t, from, to));
                to
            });
            assert!(t + AHEAD_SLOTS <= s.bound() || s.bound() == s.count(), "slot {t} bound {}", s.bound());
        }
        // A step each time a slot came within 256 of the mark.
        assert_eq!(calls, vec![(768, 1024, 2048), (1792, 2048, 3072), (2816, 3072, 4096)]);
        assert_eq!(grow_to(10, 1024, 16_384), None);
        // Never past the count.
        assert_eq!(grow_to(16_300, 16_000, 16_384), Some(16_384));
        assert_eq!(grow_to(16_383, 16_384, 16_384), None);
    }

    #[test]
    fn a_step_not_bound_ends_the_reference_at_the_mark() {
        let mut s = Slots::new(1 << 30);
        for _ in 0..769 {
            let t = s.take().unwrap();
            s.grow(t, |from, _| from);
        }
        // Slot 768 asked for a step; none was bound: R ends at 1,024, and
        // every slot handed out is under card memory.
        assert_eq!((s.count(), s.bound(), s.used()), (1024, 1024, 769));
        while s.take().is_some() {}
        assert_eq!(s.used(), 1024);
        // A small R is bound whole from the start.
        let small = Slots::new(64 * TILE);
        assert_eq!((small.count(), small.bound()), (64, 64));
    }

    #[test]
    fn a_slot_is_ready_for_the_harvests_after_its_whole_send() {
        let mut slots = Slots::new(2 * TILE);
        let mut t = TileRef::default();
        assert_eq!((t.ready(5), t.live()), (None, None), "no slot yet");
        // Its whole send rides harvest 5's sync list.
        assert_eq!(t.whole_send(&mut slots, 5), Some(0));
        assert_eq!(t.live(), Some(0), "our writes go into the slot from this list on");
        assert!(t.filled_in(5));
        assert_eq!(t.ready(5), None, "harvest 5's compare runs before its own sync list");
        assert_eq!(t.ready(4), None);
        assert_eq!((t.ready(6), t.ready(9)), (Some(0), Some(0)));
        // The list was put back (or "last sent" dropped): not ready, and our
        // writes no longer go there, until the next whole send; the slot is kept.
        t.forget();
        assert_eq!((t.ready(6), t.live()), (None, None));
        assert_eq!(t.whole_send(&mut slots, 7), Some(0), "the same slot");
        assert_eq!((t.ready(7), t.ready(8)), (None, Some(0)));
        assert_eq!(slots.used(), 1);
    }

    #[test]
    fn a_tile_that_finds_the_reference_full_has_no_slot() {
        let mut slots = Slots::new(TILE);
        let (mut a, mut b) = (TileRef::default(), TileRef::default());
        assert_eq!(a.whole_send(&mut slots, 1), Some(0));
        assert_eq!(b.whole_send(&mut slots, 1), None);
        assert_eq!((b.live(), b.ready(2), b.filled_in(1)), (None, None, false));
        // It asks again at its next whole send.
        assert_eq!(b.whole_send(&mut slots, 3), None);
    }

    #[test]
    fn entries_are_blocks_rounded_out_and_one_dispatch_a_window() {
        let t = 0x7000_0000u64;
        let pieces = [
            // Window 1, its last tile: bytes 300..1000 are blocks 1..4.
            piece(t + TILE, 2 * WINDOW - TILE, 9, 300, 1000),
            // Window 0, tile 3: the whole tile.
            piece(t, 3 * TILE, 4, 0, TILE as u32),
            // Window 51: one byte, the tile's last.
            piece(t + 2 * TILE, 51 * WINDOW + 5 * TILE, 7, TILE as u32 - 1, TILE as u32),
        ];
        let ranges = vec![(t, TILE)];
        let set = Set::new(&pieces, ranges.clone(), |blocks| {
            assert_eq!(blocks, 256 + 3 + 1);
            17
        });
        assert_eq!(
            set.entries,
            [
                Entry { base: (3 * TILE / 4) as u32, slot: 4, span: 256 << 16, id: 0 },
                Entry { base: ((WINDOW - TILE) / 4) as u32, slot: 9, span: 1 | 4 << 16, id: 1 },
                Entry { base: (5 * TILE / 4) as u32, slot: 7, span: 255 | 256 << 16, id: 2 },
            ]
        );
        assert_eq!(set.tiles, [t, t + TILE, t + 2 * TILE]);
        assert_eq!(
            set.dispatches,
            [Dispatch { window: 0, first: 0, count: 1 }, Dispatch { window: WINDOW, first: 1, count: 1 }, Dispatch { window: 51 * WINDOW, first: 2, count: 1 }]
        );
        assert_eq!((set.blocks, set.cap, set.bytes()), (260, 17, 260 * 256));
        assert_eq!(set.ranges, ranges);
        assert_eq!(set.entries[1].blocks(), 1..4);
        assert!(Set::new(&[], Vec::new(), |_| 0).is_empty());
        // An empty piece makes no entry.
        assert!(Set::new(&[piece(t, 0, 0, 5, 5)], Vec::new(), |_| 0).is_empty());
    }

    /// Two entries over one block in one dispatch would race (one reports
    /// and sets `R`, the other sees no difference): pieces of a tile whose
    /// blocks overlap or touch are one entry.
    #[test]
    fn no_block_is_in_two_entries() {
        let t = 0x100_0000u64;
        let pieces = [
            piece(t, TILE, 2, 700, 800),   // blocks 2..4
            piece(t, TILE, 2, 10, 20),     // block 0
            piece(t, TILE, 2, 250, 260),   // blocks 0..2: touches both
            piece(t, TILE, 2, 5000, 5001), // block 19
            piece(t + TILE, 2 * TILE, 3, 0, 1),
        ];
        let set = Set::new(&pieces, Vec::new(), |b| b as u32);
        let spans: Vec<(u32, std::ops::Range<u32>)> = set.entries.iter().map(|e| (e.slot, e.blocks())).collect();
        assert_eq!(spans, [(2, 0..4), (2, 19..20), (3, 0..1)]);
        assert_eq!(set.blocks, 6);
        assert_eq!(set.dispatches, [Dispatch { window: 0, first: 0, count: 3 }]);
        // Random pieces: every block of every piece is in exactly one entry.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..200 {
            let pieces: Vec<Piece> = (0..1 + next(12))
                .map(|_| {
                    let tile = next(3);
                    let from = next(TILE - 1) as u32;
                    let most = if next(2) == 0 { 600 } else { TILE };
                    let to = (u64::from(from) + 1 + next(most)).min(TILE) as u32;
                    piece(t + tile * TILE, WINDOW - TILE + tile * TILE, tile as u32, from, to)
                })
                .collect();
            let set = Set::new(&pieces, Vec::new(), |b| b as u32);
            let mut seen = std::collections::HashSet::new();
            for e in &set.entries {
                for b in e.blocks() {
                    assert!(seen.insert((set.tiles[e.id as usize], b)), "a block in two entries");
                }
            }
            for p in &pieces {
                for b in p.from / 256..p.to.div_ceil(256) {
                    assert!(seen.contains(&(p.tile, b)), "a block of a piece in no entry");
                }
            }
            assert_eq!(set.blocks as usize, seen.len());
            assert!(set.dispatches.iter().map(|d| d.count as usize).sum::<usize>() == set.entries.len());
            assert!(set.dispatches.windows(2).all(|w| w[0].window < w[1].window && w[0].first + w[0].count == w[1].first));
        }
    }

    #[test]
    fn the_cap_is_twice_the_largest_recent_find_within_its_bounds() {
        assert_eq!((CAP_MIN, CAP_MAX), (64, 131_072));
        let mut c = Caps::new(CAP_MAX);
        assert_eq!(c.cap(1_000_000), 64, "nothing seen: the least, so a quiet harvest copies little");
        assert_eq!(c.cap(50), 50, "never more than the blocks compared");
        assert_eq!(c.cap(0), 0);
        c.saw(20);
        assert_eq!(c.cap(1_000_000), 64, "twice a small find is still under the floor");
        c.saw(500);
        c.saw(90);
        assert_eq!(c.cap(1_000_000), 1000);
        assert_eq!(c.cap(700), 700);
        // A burst of the size the house showed: the history term stops at
        // CAP_HISTORY_MAX (one burst must not make the next 64 harvests copy
        // a 20 MB out buffer each); only what an overflow owes goes above it.
        c.saw(41_000);
        assert_eq!(c.cap(1_000_000), CAP_HISTORY_MAX);
        c.saw(100_000);
        assert_eq!(c.cap(1_000_000), CAP_HISTORY_MAX);
        c.owes(41_000);
        assert_eq!(c.cap(1_000_000), 41_000, "the overflowed count, once");
        c.owes(10_000_000);
        assert_eq!(c.cap(1_000_000), CAP_MAX, "never more than the out buffer holds");
        // The largest leaves the window after 64 more harvests.
        for _ in 0..HISTORY - 1 {
            c.saw(10);
        }
        assert_eq!(c.cap(1_000_000), CAP_HISTORY_MAX);
        c.saw(10);
        assert_eq!(c.cap(1_000_000), 64);
        // A pass with a larger out buffer (the harness's): the same history ceiling.
        let mut big = Caps::new(300_000);
        big.saw(120_000);
        assert_eq!(big.cap(10_000_000), CAP_HISTORY_MAX);
        big.owes(240_000);
        assert_eq!(big.cap(10_000_000), 240_000);
        // A ceiling under the floor is the floor.
        assert_eq!(Caps::new(1).cap(1_000_000), 64);
    }

    /// After an overflow the next cap is at least the count the card
    /// reported (once: for the set that carries the overflowed ranges),
    /// within the out buffer.
    #[test]
    fn the_cap_after_an_overflow_is_at_least_what_the_card_reported() {
        let mut c = Caps::new(CAP_MAX);
        // (The count alone, with nothing in the history to give it.)
        c.owes(5000);
        assert_eq!(c.cap(1_000_000), 5000);
        assert_eq!(c.cap(1_000_000), 64, "given once");
        // With the history: whichever is larger.
        c.saw(300);
        c.owes(300);
        assert_eq!(c.cap(1_000_000), 600);
        c.owes(900);
        c.owes(700);
        assert_eq!(c.cap(1_000_000), 900, "the largest owed");
        c.owes(900);
        assert_eq!(c.cap(400), 400, "never more than the blocks compared");
        c.owes(10_000_000);
        assert_eq!(c.cap(100_000_000), CAP_MAX, "never more than the out buffer holds");
    }

    /// A mirror of several windows for [`model_on`]: the tiles that hold
    /// something, by mirror offset; every other block is zeros.
    struct Sparse(std::collections::HashMap<u64, Vec<u8>>);

    impl Sparse {
        fn block(&self, m: u64) -> &[u8] {
            static ZEROS: [u8; BLOCK as usize] = [0; BLOCK as usize];
            match self.0.get(&(m / TILE * TILE)) {
                Some(t) => &t[(m % TILE) as usize..(m % TILE + BLOCK) as usize],
                None => &ZEROS,
            }
        }
    }

    /// The order of a set turns: the same entries (blocks, slots, tiles)
    /// whatever the turn, each with its index as id, a window's entries
    /// together; the window dispatched first goes round, and so does the
    /// entry a window begins with.
    #[test]
    fn the_dispatch_order_turns_from_set_to_set() {
        let t = 0x7000_0000u64;
        // Three windows: 5 tiles in window 0, 1 in window 2, 3 in window 7.
        let mut pieces = Vec::new();
        for (window, tiles) in [(0u64, 5u64), (2, 1), (7, 3)] {
            for k in 0..tiles {
                let slot = pieces.len() as u32;
                pieces.push(piece(t + u64::from(slot) * TILE, window * WINDOW + k * TILE, slot, 0, 512));
            }
        }
        let plain = Set::new(&pieces, Vec::new(), |b| b as u32);
        assert_eq!(plain, Set::rotated(&pieces, Vec::new(), 0, |b| b as u32), "turn 0 is the plain order");
        let key = |s: &Set| {
            let mut k: Vec<(u64, Entry)> = s.entries.iter().map(|e| (s.tiles[e.id as usize], Entry { id: 0, ..*e })).collect();
            k.sort_by_key(|x| x.0);
            k
        };
        let mut first_windows = Vec::new();
        let mut first_of_window_0 = std::collections::BTreeSet::new();
        for turn in 0..12u64 {
            let set = Set::rotated(&pieces, Vec::new(), turn, |b| b as u32);
            assert_eq!(key(&set), key(&plain), "turn {turn}: the same entries");
            assert_eq!((set.blocks, set.cap), (plain.blocks, plain.cap));
            assert!(set.entries.iter().enumerate().all(|(i, e)| e.id == i as u32), "an entry's id is its index");
            let mut next = 0;
            for d in &set.dispatches {
                assert_eq!(d.first, next, "turn {turn}: dispatches follow one another");
                next += d.count;
                // Every entry of the dispatch lies in its window (by its slot: the tiles were numbered window by window).
                let slots: Vec<u32> = set.entries[d.first as usize..(d.first + d.count) as usize].iter().map(|e| e.slot).collect();
                let want: std::ops::Range<u32> = match d.window / WINDOW {
                    0 => 0..5,
                    2 => 5..6,
                    _ => 6..9,
                };
                assert!(slots.iter().all(|s| want.contains(s)) && slots.len() == want.len(), "turn {turn}: {slots:?}");
                if d.window == 0 {
                    first_of_window_0.insert(slots[0]);
                    // (Turned, not shuffled: the entries follow in rising order, wrapping.)
                    assert!(slots.windows(2).all(|w| w[1] == (w[0] + 1) % 5), "turn {turn}: {slots:?}");
                }
            }
            assert_eq!(next as usize, set.entries.len());
            first_windows.push(set.dispatches[0].window / WINDOW);
        }
        assert_eq!(first_windows, [0, 2, 7, 0, 2, 7, 0, 2, 7, 0, 2, 7], "each window is first in its turn");
        assert_eq!(first_of_window_0.len(), 5, "every entry of a window begins it within a few turns: {first_of_window_0:?}");
    }

    /// The review's case: the card rewrites more blocks than the cap in a
    /// low window before **every** compare, and one block in a higher
    /// window. With the order fixed the low window takes the cap every time
    /// and the higher block is found at each compare and taken at none. With
    /// the turn it is taken as soon as its window is dispatched first.
    #[test]
    fn a_window_kept_over_the_cap_does_not_starve_the_others() {
        let t = 0x7000_0000u64;
        let cap = 256u32;
        // Window 0: two tiles (512 blocks, twice the cap). Window 3: one tile. `R`: three slots.
        let pieces = [piece(t, 0, 0, 0, TILE as u32), piece(t + TILE, TILE, 1, 0, TILE as u32), piece(t + 2 * TILE, 3 * WINDOW + 9 * TILE, 2, 0, TILE as u32)];
        let high = 3 * WINDOW + 9 * TILE;
        let run = |turned: bool| -> Option<u64> {
            let mut mirror = Sparse(std::collections::HashMap::new());
            for m in [0, TILE, high] {
                mirror.0.insert(m, vec![0u8; TILE as usize]);
            }
            let mut twin = vec![0u8; 3 * TILE as usize];
            // The higher window's one card result.
            mirror.0.get_mut(&high).unwrap()[777] = 0xEE;
            for round in 0..6u64 {
                // The card rewrites every block of window 0's two tiles.
                for m in [0, TILE] {
                    for b in mirror.0.get_mut(&m).unwrap().chunks_mut(BLOCK as usize) {
                        b[3] = b[3].wrapping_add(1 + round as u8);
                    }
                }
                let set = Set::rotated(&pieces, Vec::new(), if turned { round } else { 0 }, |_| cap);
                let out = model_on(&set, |m| mirror.block(m), &mut twin);
                let (d, got) = found_of(&set, &out);
                assert!(d.overflow() && d.taken == cap, "round {round}: the cap is full every time");
                if got.iter().any(|g| g.0 == t + 2 * TILE + 768 && g.1[9] == 0xEE) {
                    return Some(round);
                }
            }
            None
        };
        assert_eq!(run(false), None, "the fixed order starves the higher window (what the turn is for)");
        assert_eq!(run(true), Some(1), "taken at the first set that dispatches its window first");
    }

    /// Within one window: three tiles the card rewrites whole before every
    /// compare (three times the cap) and one block in a fourth tile, the
    /// last by mirror offset. The entry a window begins with moves with the
    /// turn, so the fourth tile's block is taken within a few sets.
    #[test]
    fn a_windows_last_entry_is_not_last_every_time() {
        let t = 0x7000_0000u64;
        let cap = 256u32;
        let pieces: Vec<Piece> = (0..4u64).map(|k| piece(t + k * TILE, k * TILE, k as u32, 0, TILE as u32)).collect();
        let mut mirror = vec![0u8; 4 * TILE as usize];
        let mut twin = vec![0u8; 4 * TILE as usize];
        mirror[3 * TILE as usize + 5] = 0xEE;
        let mut taken_at = None;
        for round in 0..8u64 {
            for b in mirror[..3 * TILE as usize].chunks_mut(BLOCK as usize) {
                b[3] = b[3].wrapping_add(1 + round as u8);
            }
            let set = Set::rotated(&pieces, Vec::new(), round, |_| cap);
            let (d, got) = found_of(&set, &model(&set, &mirror, &mut twin));
            assert!(d.overflow());
            if got.iter().any(|g| g.0 == t + 3 * TILE) {
                taken_at = Some(round);
                break;
            }
        }
        assert_eq!(taken_at, Some(3), "the set that begins the window at its fourth entry");
    }

    #[test]
    fn a_ranges_key_ignores_their_order_and_is_never_zero() {
        use super::ranges_key;
        let a = [(0x1000u64, 64u64), (0x9000, 4096), (0x5000, 8)];
        let b = [(0x9000u64, 4096u64), (0x5000, 8), (0x1000, 64)];
        assert_eq!(ranges_key(&a), ranges_key(&b));
        assert_ne!(ranges_key(&a), ranges_key(&a[..2]));
        assert_ne!(ranges_key(&[(0x1000, 64)]), ranges_key(&[(0x1000, 65)]));
        assert_ne!(ranges_key(&[]), 0);
    }

    #[test]
    fn the_out_buffer_is_counter_ids_and_data_on_16_bytes() {
        assert_eq!((data_at(0), out_bytes(0)), (16, 16));
        assert_eq!((data_at(1), out_bytes(1)), (32, 32 + 256));
        assert_eq!((data_at(256), out_bytes(256)), (16 + 2048, 16 + 2048 + 65536));
        for cap in [1u32, 2, 3, 63, 64, 255, 256, 257, 16_384, CAP_MAX, CAP_LIMIT] {
            assert!(data_at(cap).is_multiple_of(16) && data_at(cap) >= HEADER + u64::from(cap) * ID_BYTES);
        }
        assert_eq!(out_bytes(16_384), 16 + 131_072 + 4_194_304);
        assert_eq!(out_bytes(CAP_MIN), 16 + 512 + 16_384);
        assert_eq!(out_bytes(CAP_MAX), 16 + 1_048_576 + 33_554_432);
        // (The shader places a block's data with 32-bit arithmetic.)
        assert!(out_bytes(CAP_LIMIT) < 1 << 32);
    }

    #[test]
    fn dispatches_stay_under_the_group_limit() {
        assert_eq!([groups(0), groups(1), groups(1024), groups(1025), groups(16_384)], [(0, 0), (1, 1), (1024, 1), (1024, 2), (1024, 16)]);
        for count in [1u32, 1023, 1024, 1025, 65_535, 65_536, 1 << 22] {
            let (x, y) = groups(count);
            assert!(x <= 65_535 && y <= 65_535 && u64::from(x) * u64::from(y) >= u64::from(count));
            assert!(u64::from(x) * u64::from(y - 1) < u64::from(count), "no whole row past the count");
        }
    }

    #[test]
    fn entries_are_sixteen_little_endian_bytes() {
        let e = [Entry { base: 0x0403_0201, slot: 5, span: 1 | 4 << 16, id: 7 }];
        assert_eq!(as_bytes(&e), [1, 2, 3, 4, 5, 0, 0, 0, 1, 0, 4, 0, 7, 0, 0, 0]);
        assert_eq!(std::mem::size_of::<Entry>() as u64, ENTRY_BYTES);
    }

    /// A mirror of 4 tiles and an `R` of 4 slots, equal; tile `k` in slot `3 - k`.
    fn bed() -> (Vec<u8>, Vec<u8>, Vec<Piece>) {
        let mut mirror = vec![0u8; 4 * TILE as usize];
        mirror.iter_mut().enumerate().for_each(|(i, b)| *b = (i * 7 + i / 256) as u8);
        let mut twin = vec![0u8; 4 * TILE as usize];
        for k in 0..4usize {
            let t = TILE as usize;
            twin[(3 - k) * t..(4 - k) * t].copy_from_slice(&mirror[k * t..(k + 1) * t]);
        }
        let pieces = (0..4u64).map(|k| piece(0x100_0000 + k * TILE, k * TILE, 3 - k as u32, 0, TILE as u32)).collect();
        (mirror, twin, pieces)
    }

    fn found_of(set: &Set, out: &[u8]) -> (Decoded, Vec<(u64, Vec<u8>)>) {
        let mut got = Vec::new();
        let d = decode(set, out, |a, b| got.push((a, b.to_vec()))).unwrap();
        (d, got)
    }

    /// The model of the shader and the decoder: every changed block is found
    /// once with the mirror's bytes, no unchanged block is; `R` then equals
    /// the mirror there and a second compare finds nothing.
    #[test]
    fn a_compare_finds_exactly_the_changed_blocks_and_takes_them_into_the_reference() {
        let (mut mirror, mut twin, pieces) = bed();
        // The card writes: the first and last block of tile 0, one byte in
        // the middle of tile 2, two bytes across a block boundary of tile 3.
        mirror[0] ^= 1;
        mirror[TILE as usize - 1] ^= 0x80;
        mirror[2 * TILE as usize + 1000] ^= 2;
        mirror[3 * TILE as usize + 511] ^= 4;
        mirror[3 * TILE as usize + 512] ^= 4;
        let set = Set::new(&pieces, Vec::new(), |b| b as u32);
        let out = model(&set, &mirror, &mut twin);
        let (d, mut got) = found_of(&set, &out);
        assert_eq!(d, Decoded { count: 5, taken: 5, bad: 0 });
        assert!(!d.overflow());
        got.sort();
        let base = 0x100_0000u64;
        let want = [base, base + TILE - 256, base + 2 * TILE + 768, base + 3 * TILE + 256, base + 3 * TILE + 512];
        assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), want);
        for (a, bytes) in &got {
            let m = (a - base) as usize;
            assert_eq!(bytes[..], mirror[m..m + 256], "the mirror's bytes of the block at {a:#x}");
        }
        for k in 0..4usize {
            let t = TILE as usize;
            assert!(twin[(3 - k) * t..(4 - k) * t] == mirror[k * t..(k + 1) * t], "R is the mirror again, tile {k}");
        }
        let (d, got) = found_of(&set, &model(&set, &mirror, &mut twin));
        assert_eq!((d.count, got.len()), (0, 0), "a second compare finds nothing");
    }

    /// A cap below the changes: exactly cap blocks come back, the rest stay
    /// different in `R` and the next compares find them; none lost, none
    /// twice.
    #[test]
    fn an_overflow_leaves_the_rest_for_the_next_compare() {
        let (mut mirror, mut twin, pieces) = bed();
        let changed: Vec<usize> = (0..40).map(|k| k * 6001 % (4 * TILE as usize)).collect();
        let mut blocks = std::collections::BTreeSet::new();
        for &at in &changed {
            mirror[at] ^= 0x55;
            blocks.insert(0x100_0000 + (at as u64 / 256) * 256);
        }
        assert_eq!(blocks.len(), 40);
        let mut all = Vec::new();
        for round in 0..3 {
            let set = Set::new(&pieces, Vec::new(), |_| 16);
            let (d, got) = found_of(&set, &model(&set, &mirror, &mut twin));
            let left = 40 - 16 * round;
            assert_eq!((d.count, d.taken, d.overflow()), (left, left.min(16), left > 16), "round {round}");
            assert_eq!(got.len() as u32, left.min(16));
            all.extend(got.into_iter().map(|g| g.0));
        }
        assert_eq!(all.len(), 40, "none twice");
        assert_eq!(all.into_iter().collect::<std::collections::BTreeSet<_>>(), blocks, "none lost");
        assert!(twin.len() == mirror.len());
    }

    /// Only the entries' blocks are looked at: a change outside them (and a
    /// tile left out for want of a ready slot) is not reported and stays
    /// different.
    #[test]
    fn blocks_outside_the_entries_are_left_alone() {
        let (mut mirror, mut twin, _) = bed();
        mirror[100] ^= 1; // block 0 of tile 0
        mirror[300] ^= 1; // block 1
        mirror[1100] ^= 1; // block 4
        mirror[TILE as usize + 5] ^= 1; // tile 1: no piece
        // Bytes 300..1000 of tile 0: blocks 1..4.
        let set = Set::new(&[piece(0x100_0000, 0, 3, 300, 1000)], Vec::new(), |b| b as u32);
        let (d, got) = found_of(&set, &model(&set, &mirror, &mut twin));
        assert_eq!((d.count, got.len()), (1, 1));
        assert_eq!(got[0].0, 0x100_0000 + 256);
        let t = 3 * TILE as usize;
        assert_ne!(twin[t + 100], mirror[100], "block 0 stays different");
        assert_ne!(twin[t + 1100], mirror[1100]);
        assert_eq!(twin[t + 300], mirror[300]);
    }

    #[test]
    fn a_record_that_names_no_block_of_the_set_is_skipped_and_counted() {
        let (mut mirror, mut twin, pieces) = bed();
        mirror[5] ^= 1;
        mirror[700] ^= 1;
        let set = Set::new(&pieces[..1], Vec::new(), |_| 8);
        let mut out = model(&set, &mirror, &mut twin);
        // The second record's entry id is damaged.
        out[(HEADER + ID_BYTES) as usize] = 9;
        let (d, got) = found_of(&set, &out);
        assert_eq!(d, Decoded { count: 2, taken: 1, bad: 1 });
        assert_eq!(got.len(), 1);
        // A buffer shorter than the cap's is refused.
        assert!(decode(&set, &out[..out.len() - 1], |_, _| {}).is_err());
    }
}
