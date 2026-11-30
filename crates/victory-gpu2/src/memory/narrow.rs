//! The narrow readback (2.8, after the first live runs): card results are
//! read back **once per harvest**, not once per piece. Platform-free parts,
//! tested natively.
//!
//! - Translation records no readback copy. Each piece keeps the ranges it
//!   writes, merged (`list::Piece::written`, an `Arc`).
//! - At send, the line hands the sent pieces' ranges to [`handed`]: an `Arc`
//!   clone each, under one lock, with no per-range work on the submit thread.
//! - The next harvest worker takes everything handed over since the last
//!   one ([`take_handed`]) and unions it ([`union`]: overlapping ranges
//!   merged, so each stays in one region). It takes a written entry per
//!   range and records **one** readback list (mirror → staging) as the
//!   **first** card work of its harvest, ahead of its own sync list. On the
//!   one host queue that list runs after the batches that wrote and before
//!   any sync list of this harvest or later ones changes mirror bytes.
//! - **`through`.** The readback list of harvest `H` (numbered by the first
//!   epoch it serves) runs after the sync lists of every harvest numbered
//!   below `H`: the line sends harvests' card work in epoch order, oldest
//!   first, whichever batch takes them. It runs before `H`'s own sync list.
//!   So the bytes it copies are the card's results over "last sent" as the
//!   harvests below `H` left it: `through = H - 1` ([`through_of`]; test
//!   `a_readback_runs_after_every_earlier_sync_and_before_its_own`).
//! - Its entries land at the landing of the batch that took `H`'s card work,
//!   **before** that batch's `Landing::Harvested` (which lets the next
//!   harvest drop the undo entries of `H`'s own sync, which the landing needs),
//!   and are released there.
//! - Each entry is its own (one harvest, one landing), so two submissions
//!   of one list never share staging (rule 4b gone for written ranges).
//! - shortcut: the title sees card results one batch later than with a
//!   readback per piece. If no batch follows for a while, the readback waits
//!   for the next harvest.
//! - **Writes in flight** ([`InFlight`]): a card tile is "in flight" from the
//!   harvest that takes a range covering it until that range's readback
//!   lands. A tile with nothing in flight has the card's results in "last
//!   sent", so the mirror equals "last sent" there and a harvest may send
//!   equal bytes ([`super::harvest::join`]). A translation counts its tiles
//!   in flight while it lives (`writes_alive`). shortcut: a recording
//!   translated after a harvest planned a join, and sent before that
//!   harvest's card work, has its results overwritten in the joined gaps
//!   (the same window as a tile's first `card_writes`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::{HarvestEpoch, TILE};

/// Written ranges of batches sent since the last harvest took them.
static HANDED: Mutex<Vec<Arc<Vec<(u64, u64)>>>> = Mutex::new(Vec::new());

/// The line sent pieces that wrote `ranges` (submit thread: `Arc` clones).
pub fn handed(ranges: impl IntoIterator<Item = Arc<Vec<(u64, u64)>>>) {
    let mut h = HANDED.lock().unwrap_or_else(|e| e.into_inner());
    h.extend(ranges.into_iter().filter(|r| !r.is_empty()));
}

/// The tiles of ranges handed over and not yet taken by a harvest: a
/// write in flight from its send (the harvest's join must not touch them).
pub(crate) fn pending_tiles() -> std::collections::HashSet<u64> {
    let h = HANDED.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = std::collections::HashSet::new();
    for set in h.iter() {
        for &(at, len) in set.iter() {
            for t in InFlight::span(at, len) {
                out.insert(t * TILE);
            }
        }
    }
    out
}

/// Everything handed over since the last take (the harvest worker).
pub(crate) fn take_handed() -> Vec<Arc<Vec<(u64, u64)>>> {
    std::mem::take(&mut *HANDED.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The ranges of `sets`, overlapping ones merged, by address. Ranges that
/// merely touch stay apart (they may lie in two regions).
pub(crate) fn union(sets: &[Arc<Vec<(u64, u64)>>]) -> Vec<(u64, u64)> {
    let mut r: Vec<(u64, u64)> = sets.iter().flat_map(|s| s.iter().copied()).filter(|&(_, l)| l > 0).collect();
    r.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(r.len());
    for (a, len) in r {
        let end = a.saturating_add(len);
        if let Some(last) = out.last_mut() {
            let last_end = last.0 + last.1;
            if a < last_end {
                last.1 = last_end.max(end) - last.0;
                continue;
            }
        }
        out.push((a, end - a));
    }
    out
}

/// The `through` of the readback entries of the harvest numbered `first`:
/// every harvest below it has had its sync list run before the readback
/// copy, and none at or above it.
pub(crate) fn through_of(first: u64) -> HarvestEpoch {
    HarvestEpoch(first.saturating_sub(1))
}

/// Card tiles with a write whose readback has not landed: how many ranges.
#[derive(Debug, Default)]
pub(crate) struct InFlight(HashMap<u64, u32>);

impl InFlight {
    fn span(at: u64, len: u64) -> std::ops::Range<u64> {
        at / TILE..at.saturating_add(len).div_ceil(TILE)
    }

    pub fn add(&mut self, at: u64, len: u64) {
        for t in Self::span(at, len) {
            *self.0.entry(t * TILE).or_default() += 1;
        }
    }

    pub fn sub(&mut self, at: u64, len: u64) {
        for t in Self::span(at, len) {
            if let Some(n) = self.0.get_mut(&(t * TILE)) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    self.0.remove(&(t * TILE));
                }
            }
        }
    }

    /// The tiles (addresses) with a write in flight.
    pub fn tiles(&self) -> std::collections::HashSet<u64> {
        self.0.keys().copied().collect()
    }

    /// Whether title tile `tile` (its address) has a write in flight.
    pub fn has(&self, tile: u64) -> bool {
        self.0.contains_key(&(tile / TILE * TILE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_union_merges_overlaps_across_batches_and_keeps_touching_ranges_apart() {
        let a = Arc::new(vec![(0x1000, 0x100), (0x5000, 0x10)]);
        let b = Arc::new(vec![(0x1080, 0x100), (0x1180, 8), (0x5000, 0x10)]);
        assert_eq!(union(&[a, b]), vec![(0x1000, 0x180), (0x1180, 8), (0x5000, 0x10)]);
        assert!(union(&[]).is_empty());
    }

    #[test]
    fn a_write_is_in_flight_until_every_range_over_it_landed() {
        let mut f = InFlight::default();
        f.add(TILE + 10, 20);
        f.add(TILE + 100, TILE);
        assert!(f.has(TILE) && f.has(2 * TILE) && !f.has(0));
        f.sub(TILE + 10, 20);
        assert!(f.has(TILE), "the second range still covers it");
        f.sub(TILE + 100, TILE);
        assert!(!f.has(TILE) && !f.has(2 * TILE));
    }

    /// The line's order on the one host queue: each take sends the card work
    /// of every harvest done and not taken, oldest first, then its batch. A
    /// harvest's work is [readback, sync]. For every readback, the syncs that
    /// ran before it must be exactly the harvests below its own number.
    #[test]
    fn a_readback_runs_after_every_earlier_sync_and_before_its_own() {
        // Harvests numbered by first epoch, taken in bundles: (take's epoch).
        let harvests = [1u64, 2, 4, 5, 9];
        let takes = [2u64, 2, 5, 9];
        let mut queue: Vec<(char, u64)> = Vec::new();
        let mut taken = 0;
        for &e in &takes {
            for &h in harvests.iter().filter(|&&h| h > taken && h <= e) {
                queue.push(('r', h));
                queue.push(('s', h));
            }
            taken = taken.max(e);
            queue.push(('b', e));
        }
        for (i, &(k, h)) in queue.iter().enumerate() {
            if k != 'r' {
                continue;
            }
            let synced: Vec<u64> = queue[..i].iter().filter(|x| x.0 == 's').map(|x| x.1).collect();
            let through = through_of(h).0;
            assert!(synced.iter().all(|&s| s <= through), "a sync at or above {h} ran before its readback");
            assert!(harvests.iter().filter(|&&s| s <= through).all(|s| synced.contains(s)), "a sync below {h} ran after");
        }
        assert_eq!(through_of(1), HarvestEpoch(0));
    }
}
