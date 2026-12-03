//! The address directory: title address → mirror place, with lock-free
//! lookups (two atomic loads a tile), and which mirror tiles are bound.
//!
//! A **region** is a range of title addresses the mirror holds contiguously:
//! a title allocation, a page pool, an upload arena. It gets a range of the
//! mirror's reserved buffer when it is added, and keeps it: its tiles are at
//! `mirror + (address - start)`, so one title buffer is always one
//! [`MirrorRange`](super::MirrorRange) and never needs splitting. Regions are
//! never moved or freed. When the title frees one its tiles stop answering
//! (`remove`); an allocation of the same range later takes it back with its
//! bound tiles (bound once, never rebound). One of another shape gets a
//! fresh region, and the old one's mirror range stays orphaned (counted).
//!
//! Aliases need nothing here: every title address has its own mirror tile,
//! whatever physical page it shows (`super::physical` keeps which).
//!
//! Lookups (`lookup`, `locate`, `mirror_of`) take no lock. Changes (`add`,
//! `remove`, `bind_mark`) are serialized by the caller's lock on the
//! directory's change state (`Directory::change`).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

use super::TILE;

/// Title addresses the directory covers: 47 bits (user space).
const ADDRESS_BITS: u32 = 47;
const TILE_BITS: u32 = 16;
/// Tiles a second-level piece covers (4 GiB of title addresses).
const PIECE_BITS: u32 = 16;
const PIECES: usize = 1 << (ADDRESS_BITS - TILE_BITS - PIECE_BITS);
const PIECE: usize = 1 << PIECE_BITS;
/// Regions there can be.
pub(crate) const MAX_REGIONS: usize = 1 << 16;

/// What kind of memory a region is: how its dirtiness is found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegionKind {
    /// Private memory with write watching (title allocations, upload arenas).
    Watched,
    /// A page pool: views of physical pages are mapped in it (guards).
    Pool,
}

/// A region, fixed once published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Region {
    /// Title address and length, whole tiles.
    pub start: u64,
    pub len: u64,
    /// Byte offset of `start` in the mirror buffer.
    pub mirror: u64,
    pub kind: RegionKind,
}

impl Region {
    pub fn end(&self) -> u64 {
        self.start + self.len
    }
    /// The mirror offset of title address `at` (inside the region).
    pub fn mirror_of(&self, at: u64) -> u64 {
        self.mirror + (at - self.start)
    }
}

type Piece = [AtomicU32; PIECE];

/// The directory. One per core ([`super::directory`]); tests make their own.
pub(crate) struct Directory {
    /// Title tile → region id + 1 (0: none).
    map: Box<[AtomicPtr<Piece>]>,
    /// Region id → region (never freed).
    regions: Box<[AtomicPtr<Region>]>,
    /// One bit per mirror tile: bound to card memory.
    bound: Box<[AtomicU64]>,
    /// One bit per mirror tile: tracked (its dirtiness is wanted by a
    /// subscriber, the texture uploads, though no card memory holds it).
    tracked: Box<[AtomicU64]>,
    /// One bit per mirror tile: the title tile it mirrors is sealed (2.8h,
    /// `harvest::seal`). Advisory: set before the tile is made no-access,
    /// cleared once it is not sealed any more; a set bit is confirmed under
    /// the card lock. A title fault looks at it first and takes the card
    /// lock only when it is set (`VICTORY_CARD_LOCK`, on by default).
    sealed: Box<[AtomicU64]>,
    /// The mirror's size in bytes.
    capacity: u64,
    /// Moves whenever an address that [`Directory::locate`] refused may now
    /// be located: after tiles are marked bound, after a removed region is
    /// taken back (its tiles are still bound), and when the card side comes
    /// up ([`Directory::locatable_moved`]). Always bumped **after** the
    /// change is visible to `locate`: whoever reads the epoch, then fails to
    /// locate, and later sees the same epoch, knows nothing became
    /// locatable in between.
    locatable: AtomicU64,
    pub change: Mutex<Changes>,
}

/// What only changes need (under [`Directory::change`]).
#[derive(Default)]
pub(crate) struct Changes {
    /// Next free mirror byte.
    cursor: u64,
    regions: u32,
    /// Live regions by start.
    live: BTreeMap<u64, u32>,
    /// Removed regions by (start, len), to be taken back.
    dormant: BTreeMap<(u64, u64), u32>,
    /// Mirror bytes of regions that cannot come back; adds refused for lack of room.
    pub orphaned: u64,
    pub refused: u64,
}

/// Why `add` did not give a region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddError {
    /// The range overlaps a live region of another shape.
    Overlaps,
    /// The mirror (or the region table) is full.
    Full,
    /// Outside the addresses the directory covers.
    OutOfRange,
}

impl Directory {
    /// A directory for a mirror of `capacity` bytes (whole tiles).
    pub fn new(capacity: u64) -> Directory {
        let tiles = capacity / TILE;
        Directory {
            map: (0..PIECES).map(|_| AtomicPtr::new(std::ptr::null_mut())).collect(),
            regions: (0..MAX_REGIONS).map(|_| AtomicPtr::new(std::ptr::null_mut())).collect(),
            bound: (0..tiles.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            tracked: (0..tiles.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            sealed: (0..tiles.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            capacity,
            locatable: AtomicU64::new(0),
            change: Mutex::new(Changes::default()),
        }
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// The locatable epoch (see the field).
    pub fn locatable(&self) -> u64 {
        self.locatable.load(Ordering::Acquire)
    }

    /// Something may have become locatable by a change outside the directory
    /// (the card side was made: views of the mirror can exist now).
    pub fn locatable_moved(&self) {
        self.locatable.fetch_add(1, Ordering::AcqRel);
    }

    fn slot(&self, tile: u64) -> Option<&AtomicU32> {
        let piece = self.map.get((tile >> PIECE_BITS) as usize)?.load(Ordering::Acquire);
        // SAFETY: null or a piece made by `slot_made`, never freed.
        unsafe { piece.as_ref() }.map(|p| &p[(tile as usize) & (PIECE - 1)])
    }

    fn slot_made(&self, tile: u64) -> Option<&AtomicU32> {
        let place = self.map.get((tile >> PIECE_BITS) as usize)?;
        if place.load(Ordering::Acquire).is_null() {
            let piece: Box<Piece> = (0..PIECE).map(|_| AtomicU32::new(0)).collect::<Vec<_>>().try_into().ok()?;
            let piece = Box::into_raw(piece);
            if place.compare_exchange(std::ptr::null_mut(), piece, Ordering::AcqRel, Ordering::Acquire).is_err() {
                // SAFETY: made just now; another one is there.
                drop(unsafe { Box::from_raw(piece) });
            }
        }
        self.slot(tile)
    }

    fn region(&self, id: u32) -> Option<&Region> {
        let p = self.regions.get(id as usize)?.load(Ordering::Acquire);
        // SAFETY: null or a region published by `add`, never freed or changed.
        unsafe { p.as_ref() }
    }

    /// The live region holding title address `at`, and its id. No lock.
    pub fn lookup(&self, at: u64) -> Option<(u32, &Region)> {
        let id = self.slot(at / TILE)?.load(Ordering::Acquire).checked_sub(1)?;
        Some((id, self.region(id)?))
    }

    /// The mirror offset of title address `at`. No lock.
    pub fn mirror_of(&self, at: u64) -> Option<u64> {
        self.lookup(at).map(|(_, r)| r.mirror_of(at))
    }

    /// `[at, at + len)` as one mirror byte range, if one live region holds
    /// it and every tile of it is bound. No lock (a walk of the bound bits).
    pub fn locate(&self, at: u64, len: u64) -> Option<(u64, u64)> {
        if len == 0 {
            return None;
        }
        let (id, r) = self.lookup(at)?;
        let last = at.checked_add(len - 1)?;
        if last >= r.end() || self.lookup(last).map(|(i, _)| i) != Some(id) {
            return None;
        }
        let m = r.mirror_of(at);
        self.all_bound(m / TILE, (m + len).div_ceil(TILE)).then_some((m, len))
    }

    /// Adds region `[start, start + len)` (rounded out to tiles) of `kind`,
    /// or gives back the one of exactly that range (live, or removed and
    /// taken back now). Its id.
    pub fn add(&self, start: u64, len: u64, kind: RegionKind) -> Result<u32, AddError> {
        let (start, end) = (start / TILE * TILE, start.saturating_add(len).div_ceil(TILE) * TILE);
        if start >= end || end > 1 << ADDRESS_BITS {
            return Err(AddError::OutOfRange);
        }
        let len = end - start;
        let mut c = self.change.lock().unwrap_or_else(|e| e.into_inner());
        // Live regions overlapping it.
        let over: Vec<u32> = c
            .live
            .range(..end)
            .rev()
            .map(|(_, &id)| id)
            .take_while(|&id| self.region(id).is_some_and(|r| r.end() > start))
            .collect();
        if let [id] = over[..]
            && self.region(id).is_some_and(|r| r.start == start && r.len == len && r.kind == kind)
        {
            return Ok(id);
        }
        if !over.is_empty() {
            return Err(AddError::Overlaps);
        }
        let mut back = false;
        let id = if let Some(id) = c.dormant.remove(&(start, len)).filter(|&id| self.region(id).is_some_and(|r| r.kind == kind)) {
            back = true;
            id
        } else {
            if c.regions as usize >= MAX_REGIONS || c.cursor + len > self.capacity {
                c.refused += 1;
                crate::gauges::MIRROR_REFUSED.add(1);
                return Err(AddError::Full);
            }
            let id = c.regions;
            let region = Box::into_raw(Box::new(Region { start, len, mirror: c.cursor, kind }));
            self.regions[id as usize].store(region, Ordering::Release);
            c.regions += 1;
            c.cursor += len;
            crate::gauges::MIRROR_REGIONS.set(u64::from(c.regions));
            // A dormant region inside this range will not come back.
            let gone: Vec<(u64, u64)> = c.dormant.range((start, 0)..(end, 0)).map(|(k, _)| *k).collect();
            for k in gone {
                c.dormant.remove(&k);
                c.orphaned += k.1;
            }
            id
        };
        for tile in start / TILE..end / TILE {
            match self.slot_made(tile) {
                Some(s) => s.store(id + 1, Ordering::Release),
                None => return Err(AddError::OutOfRange),
            }
        }
        c.live.insert(start, id);
        if back {
            // Taken back with whatever tiles it had bound: addresses in it
            // may be located again, with no bind call anywhere. After the
            // tiles answer (the stores above).
            self.locatable_moved();
        }
        Ok(id)
    }

    /// The title freed `[start, start + len)`: the live regions wholly inside
    /// stop answering (kept, to be taken back by an `add` of the same
    /// range). Those it only overlaps stay. The removed regions.
    pub fn remove(&self, start: u64, len: u64) -> Vec<Region> {
        let end = start.saturating_add(len);
        let mut c = self.change.lock().unwrap_or_else(|e| e.into_inner());
        let inside: Vec<(u64, u32)> = c
            .live
            .range(start..end)
            .filter(|(_, id)| self.region(**id).is_some_and(|r| r.end() <= end))
            .map(|(&s, &id)| (s, id))
            .collect();
        let mut out = Vec::new();
        for (s, id) in inside {
            let r = *self.region(id).expect("a live region is published");
            for tile in r.start / TILE..r.end() / TILE {
                if let Some(slot) = self.slot(tile) {
                    slot.store(0, Ordering::Release);
                }
            }
            c.live.remove(&s);
            if let Some(old) = c.dormant.insert((r.start, r.len), id) {
                c.orphaned += self.region(old).map_or(0, |o| o.len);
            }
            out.push(r);
        }
        out
    }

    /// The live regions overlapping `[start, end)`, in order.
    pub fn live_in(&self, start: u64, end: u64) -> Vec<Region> {
        let c = self.change.lock().unwrap_or_else(|e| e.into_inner());
        let first = c.live.range(..=start).next_back().map_or(start, |(&s, _)| s);
        c.live.range(first..end).filter_map(|(_, &id)| self.region(id).copied()).filter(|r| r.end() > start).collect()
    }

    /// Every live region.
    pub fn live(&self) -> Vec<Region> {
        self.live_in(0, u64::MAX)
    }

    pub fn is_bound(&self, mirror_tile: u64) -> bool {
        self.bound.get((mirror_tile / 64) as usize).is_some_and(|w| w.load(Ordering::Acquire) & 1 << (mirror_tile % 64) != 0)
    }

    /// Whether mirror tiles `[first, last)` are all bound.
    pub fn all_bound(&self, first: u64, last: u64) -> bool {
        let mut t = first;
        while t < last {
            let Some(w) = self.bound.get((t / 64) as usize) else { return false };
            let until = ((t / 64 + 1) * 64).min(last);
            let mask = mask(t % 64, until - (t / 64) * 64);
            if w.load(Ordering::Acquire) & mask != mask {
                return false;
            }
            t = until;
        }
        true
    }

    /// The unbound runs of mirror tiles `[first, last)`: (first, count).
    pub fn unbound_runs(&self, first: u64, last: u64) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        for t in first..last.min(self.capacity / TILE) {
            if !self.is_bound(t) {
                match out.last_mut() {
                    Some((f, n)) if *f + *n == t => *n += 1,
                    _ => out.push((t, 1)),
                }
            }
        }
        out
    }

    /// Notes mirror tiles `[first, first + count)` bound (after the card has
    /// them, before anything may `locate` them).
    pub fn bind_mark(&self, first: u64, count: u64) {
        for t in first..first + count {
            if let Some(w) = self.bound.get((t / 64) as usize) {
                w.fetch_or(1 << (t % 64), Ordering::AcqRel);
            }
        }
        // After the marks (a bump before them could be read, the locate
        // still fail, and the epoch never move again).
        self.locatable_moved();
    }

    /// Whether mirror tile `mirror_tile` is tracked ([`Directory::set_tracked`]).
    pub fn is_tracked(&self, mirror_tile: u64) -> bool {
        self.tracked.get((mirror_tile / 64) as usize).is_some_and(|w| w.load(Ordering::Acquire) & 1 << (mirror_tile % 64) != 0)
    }

    /// How many of mirror tiles `[from, to)` are tracked (a count, word by word: as many as
    /// [`is_tracked`](Self::is_tracked) says yes to; tiles past the directory count none).
    pub fn tracked_count(&self, from: u64, to: u64) -> u64 {
        let mut n = 0u64;
        let mut t = from;
        while t < to {
            let (w, bit) = ((t / 64) as usize, t % 64);
            let span = (64 - bit).min(to - t);
            let Some(word) = self.tracked.get(w) else { break };
            let mask = if span == 64 { u64::MAX } else { ((1u64 << span) - 1) << bit };
            n += u64::from((word.load(Ordering::Acquire) & mask).count_ones());
            t += span;
        }
        n
    }

    /// Bits of mirror tiles `[64 w, 64 w + 64)` bound or tracked ([`is_watched`](Self::is_watched)
    /// a word at a time; 0 past the end).
    pub fn watched_word(&self, w: usize) -> u64 {
        self.bound.get(w).map_or(0, |b| b.load(Ordering::Acquire)) | self.tracked_word(w)
    }

    /// Bits of mirror tiles `[64 w, 64 w + 64)` tracked (0 past the end).
    pub fn tracked_word(&self, w: usize) -> u64 {
        self.tracked.get(w).map_or(0, |b| b.load(Ordering::Acquire))
    }

    /// Whether the harvest looks at mirror tile `mirror_tile`: bound or tracked.
    pub fn is_watched(&self, mirror_tile: u64) -> bool {
        self.is_bound(mirror_tile) || self.is_tracked(mirror_tile)
    }

    /// Marks mirror tile `mirror_tile` tracked or not (the spine counts who
    /// asks, `Spine::track`).
    pub fn set_tracked(&self, mirror_tile: u64, on: bool) {
        if let Some(w) = self.tracked.get((mirror_tile / 64) as usize) {
            let bit = 1 << (mirror_tile % 64);
            if on {
                w.fetch_or(bit, Ordering::AcqRel);
            } else {
                w.fetch_and(!bit, Ordering::AcqRel);
            }
        }
    }

    /// Whether mirror tile `mirror_tile`'s sealed bit is set ([`Directory::set_sealed`]).
    pub fn is_sealed(&self, mirror_tile: u64) -> bool {
        self.sealed.get((mirror_tile / 64) as usize).is_some_and(|w| w.load(Ordering::Acquire) & 1 << (mirror_tile % 64) != 0)
    }

    /// Sets or clears mirror tile `mirror_tile`'s sealed bit (card lock held:
    /// set before the tile is protected, cleared after it stops being sealed).
    pub fn set_sealed(&self, mirror_tile: u64, on: bool) {
        if let Some(w) = self.sealed.get((mirror_tile / 64) as usize) {
            let bit = 1 << (mirror_tile % 64);
            if on {
                w.fetch_or(bit, Ordering::AcqRel);
            } else {
                w.fetch_and(!bit, Ordering::AcqRel);
            }
        }
    }

    /// Mirror bytes orphaned and adds refused so far.
    pub fn losses(&self) -> (u64, u64) {
        let c = self.change.lock().unwrap_or_else(|e| e.into_inner());
        (c.orphaned, c.refused)
    }

    /// The mirror cursor: the highest mirror offset handed out so far (the
    /// used mirror is `[0, cursor)`).
    pub fn cursor(&self) -> u64 {
        self.change.lock().unwrap_or_else(|e| e.into_inner()).cursor
    }

    /// [`cursor`](Self::cursor) if the regions' lock is free now (the watch:
    /// it never waits for a lock).
    pub fn cursor_now(&self) -> Option<u64> {
        match self.change.try_lock() {
            Ok(c) => Some(c.cursor),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner().cursor),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
}

/// Bits `[from, to)` of a word.
fn mask(from: u64, to: u64) -> u64 {
    let high = if to >= 64 { u64::MAX } else { (1u64 << to) - 1 };
    high & !((1u64 << from) - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: u64 = 1 << 30;

    #[test]
    fn the_tracked_count_is_the_tiles_is_tracked_says_yes_to() {
        let d = Directory::new(G / 4);
        let tiles = G / 4 / TILE;
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut r = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for _ in 0..600 {
            d.set_tracked(r(tiles), r(3) != 0);
        }
        for _ in 0..3000 {
            let from = r(tiles + 70);
            let to = from + r(300);
            let want = (from..to).filter(|&k| d.is_tracked(k)).count() as u64;
            assert_eq!(d.tracked_count(from, to), want, "[{from}, {to})");
        }
    }

    #[test]
    fn a_region_is_contiguous_in_the_mirror_and_located_once_bound() {
        let d = Directory::new(4 * G);
        let a = d.add(0x1_0000_0000, 3 * TILE, RegionKind::Watched).unwrap();
        let b = d.add(0x2_0000_0000 + 5, TILE, RegionKind::Pool).unwrap();
        assert_ne!(a, b);
        assert_eq!(d.mirror_of(0x1_0000_0000 + TILE + 7), Some(TILE + 7));
        assert_eq!(d.mirror_of(0x2_0000_0000 + 9), Some(3 * TILE + 9));
        assert_eq!(d.locate(0x1_0000_0000, 16), None, "not bound yet");
        d.bind_mark(0, 2);
        assert_eq!(d.locate(0x1_0000_0000 + 4, 2 * TILE - 4), Some((4, 2 * TILE - 4)));
        assert_eq!(d.locate(0x1_0000_0000, 2 * TILE + 1), None, "third tile unbound");
        assert_eq!(d.unbound_runs(0, 4), vec![(2, 2)]);
        assert_eq!(d.lookup(0x1_0000_0000 + 3 * TILE), None);
    }

    #[test]
    fn a_range_across_two_regions_is_not_located() {
        let d = Directory::new(G);
        d.add(0x10_0000, TILE, RegionKind::Watched).unwrap();
        d.add(0x10_0000 + TILE, TILE, RegionKind::Watched).unwrap();
        d.bind_mark(0, 2);
        assert!(d.locate(0x10_0000, TILE).is_some());
        assert_eq!(d.locate(0x10_0000 + TILE - 4, 8), None);
    }

    #[test]
    fn freed_regions_come_back_with_their_tiles_and_overlaps_are_refused() {
        let d = Directory::new(G);
        let a = d.add(0x40_0000, 2 * TILE, RegionKind::Watched).unwrap();
        assert_eq!(d.add(0x40_0000, 2 * TILE, RegionKind::Watched), Ok(a), "same range: same region");
        assert_eq!(d.add(0x40_0000 + TILE, 2 * TILE, RegionKind::Watched), Err(AddError::Overlaps));
        d.bind_mark(0, 2);
        assert_eq!(d.remove(0x40_0000, 2 * TILE).len(), 1);
        assert_eq!(d.lookup(0x40_0000), None);
        assert_eq!(d.add(0x40_0000, 2 * TILE, RegionKind::Watched), Ok(a), "taken back");
        assert!(d.locate(0x40_0000, 2 * TILE).is_some(), "with its bound tiles");
        d.remove(0x40_0000, 2 * TILE);
        let c = d.add(0x40_0000, 4 * TILE, RegionKind::Watched).unwrap();
        assert_ne!(c, a);
        assert_eq!(d.mirror_of(0x40_0000), Some(2 * TILE));
        assert_eq!(d.losses().0, 2 * TILE, "the old range is orphaned");
    }

    /// The locatable epoch moves whenever a refused `locate` may now succeed,
    /// and only after it can: at a bind mark, and when a removed region is
    /// taken back with its bound tiles (no bind call is made then).
    #[test]
    fn the_locatable_epoch_moves_when_an_address_becomes_locatable() {
        let d = Directory::new(G);
        let e0 = d.locatable();
        d.add(0x40_0000, 2 * TILE, RegionKind::Watched).unwrap();
        assert_eq!(d.locate(0x40_0000, 64), None);
        assert_eq!(d.locatable(), e0, "a new region has no bound tile: nothing became locatable");
        d.bind_mark(0, 1);
        let e1 = d.locatable();
        assert_ne!(e1, e0, "bound");
        assert!(d.locate(0x40_0000, 64).is_some());
        // The region leaves: nothing becomes locatable.
        d.remove(0x40_0000, 2 * TILE);
        assert_eq!(d.locate(0x40_0000, 64), None);
        assert_eq!(d.locatable(), e1);
        // It comes back with its bound tile, without any bind.
        d.add(0x40_0000, 2 * TILE, RegionKind::Watched).unwrap();
        assert!(d.locate(0x40_0000, 64).is_some());
        assert_ne!(d.locatable(), e1, "taken back");
        // The same live region asked for again: no change.
        let e2 = d.locatable();
        d.add(0x40_0000, 2 * TILE, RegionKind::Watched).unwrap();
        assert_eq!(d.locatable(), e2);
        // The card side coming up is told from outside.
        d.locatable_moved();
        assert_ne!(d.locatable(), e2);
    }

    /// The descriptor sync's retry rule against the epoch: slots made
    /// unmirrored are retried once after each bind mark, region taken back or
    /// card init, and not at all while nothing becomes locatable (the mirror
    /// room full: every sync used to retry all of them).
    #[test]
    fn unmirrored_slots_are_retried_only_when_something_became_locatable() {
        use crate::descriptor::round::retry_unmirrored;
        let d = Directory::new(G);
        d.add(0x40_0000, 2 * TILE, RegionKind::Watched).unwrap();
        // The heap's first sync: never retried yet.
        let mut retried_at = u64::MAX;
        let mut retries = 0;
        let mut sync = |d: &Directory| {
            let now = d.locatable();
            if retry_unmirrored(retried_at, now) {
                retried_at = now;
                retries += 1;
            }
            retries
        };
        assert_eq!(sync(&d), 1);
        // The room is full: no bind succeeds, and no sync retries.
        for _ in 0..1000 {
            assert_eq!(sync(&d), 1);
        }
        // A bind: one retry, at the next sync.
        d.bind_mark(0, 1);
        assert_eq!(sync(&d), 2);
        assert_eq!(sync(&d), 2);
        // The region leaves and comes back (no bind call anywhere): one retry.
        d.remove(0x40_0000, 2 * TILE);
        assert_eq!(sync(&d), 2);
        d.add(0x40_0000, 2 * TILE, RegionKind::Watched).unwrap();
        assert_eq!(sync(&d), 3);
        // The card side comes up.
        d.locatable_moved();
        assert_eq!(sync(&d), 4);
        assert_eq!(sync(&d), 4);
    }

    /// A reader that sees the epoch move finds the tiles bound: the bump
    /// comes after the marks, never before.
    #[test]
    fn the_locatable_epoch_never_moves_before_the_tiles_answer() {
        let d = std::sync::Arc::new(Directory::new(64 * G));
        const N: u64 = 2000;
        for i in 0..N {
            d.add(0x100_0000_0000 + i * TILE, TILE, RegionKind::Watched).unwrap();
        }
        let r = d.clone();
        let reader = std::thread::spawn(move || {
            let mut seen = 0;
            while seen < N {
                let e = r.locatable();
                // Every bind mark up to epoch `e` is visible.
                for i in seen..e.min(N) {
                    assert!(r.locate(0x100_0000_0000 + i * TILE, 16).is_some(), "epoch {e} moved before tile {i} answered");
                }
                seen = e.min(N);
            }
        });
        for i in 0..N {
            d.bind_mark(i, 1);
        }
        reader.join().unwrap();
    }

    #[test]
    fn a_full_mirror_refuses() {
        let d = Directory::new(2 * TILE);
        d.add(0x1000_0000, TILE, RegionKind::Watched).unwrap();
        assert_eq!(d.add(0x2000_0000, 2 * TILE, RegionKind::Watched), Err(AddError::Full));
        assert_eq!(d.losses().1, 1);
        assert_eq!(d.add(1 << 47, TILE, RegionKind::Watched), Err(AddError::OutOfRange));
    }

    #[test]
    fn lookups_race_with_adds() {
        let d = std::sync::Arc::new(Directory::new(64 * G));
        let r = d.clone();
        let reader = std::thread::spawn(move || {
            let mut seen = 0;
            for i in 0..200_000u64 {
                if let Some((_, reg)) = r.lookup(0x100_0000_0000 + (i % 1000) * TILE) {
                    assert!(reg.start <= 0x100_0000_0000 + (i % 1000) * TILE);
                    seen += 1;
                }
            }
            seen
        });
        for i in 0..1000u64 {
            d.add(0x100_0000_0000 + i * TILE, TILE, RegionKind::Watched).unwrap();
        }
        reader.join().unwrap();
        assert_eq!(d.live().len(), 1000);
    }
}
