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
//! - **Carried ranges** (2.8b, [`read_back`]). A range the harvest cannot
//!   read back now (no staging room, no entry left, the readback list not
//!   recorded) is **not** given up: nothing is forced and "last sent" is not
//!   touched (run s28b-r4-scatter: giving such ranges up sent ~11,000 card
//!   tiles a second up whole, over card results not landed). It is handed
//!   back ([`carry`]) and the next harvest's readback step takes it again
//!   with whatever was handed meanwhile. The card's bytes wait in the mirror:
//!   a sync list sends exact runs of what the title changed and nothing else
//!   (a carried range is in the hand-over, so its tiles count as in flight
//!   and are never joined). The harvest `H'` that does read it gives it its
//!   own `through = H' - 1`, as for any range: its copy runs after the sync
//!   lists of every harvest below `H'`, the carrying one included, so the
//!   bytes it copies are the card's results over "last sent" as those left
//!   it, and the landing diffs against exactly that (`Spine::land` undoes
//!   what harvests above `H' - 1` sent). A byte the title stored and a sync
//!   list sent meanwhile over a card result is the title's everywhere (the
//!   same race as a store during the batch). A range of more than
//!   [`Stage::piece`] bytes is split into pieces of at most that, each an
//!   entry of its own; pieces fare one by one.
//!   shortcut: nothing bounds how long a range is carried (ledger): its card
//!   results reach title memory when it finds room, and `rb_carried` counts
//!   it at every harvest until then.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::harvest::Spine;
use super::instr::{self, N, Src};
use super::{HarvestEpoch, ReadbackIndex, TILE, Taken};

/// Written ranges of batches sent since the last harvest took them.
static HANDED: Mutex<Vec<Arc<Vec<(u64, u64)>>>> = Mutex::new(Vec::new());

/// Whether the hand-over's lock is taken right now (a look by the watch).
pub(crate) fn busy() -> bool {
    super::held::busy(&HANDED)
}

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

/// Ranges a harvest could not read back now ([`read_back`]): back into the
/// hand-over, for the next harvest's readback step. Until then their tiles
/// count as in flight ([`pending_tiles`]).
pub(crate) fn carry(ranges: Vec<(u64, u64)>) {
    if !ranges.is_empty() {
        HANDED.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::new(ranges));
    }
}

/// How the copy of one readback entry went ([`Stage::record`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Copied {
    /// Recorded: mirror → staging.
    Yes,
    /// No staging room now: the range is carried.
    NoRoom,
    /// The range cannot be read back at all (not one wholly bound piece of
    /// the mirror any more): a true failure.
    Lost,
}

/// What the readback step needs of the card side (`memory::CardStage`; a
/// fake in the native tests).
pub(crate) trait Stage {
    /// The most bytes one entry reads back: longer ranges are split.
    fn piece(&self) -> u64;
    /// Whether `[at, at + len)` is title memory whose card results are read
    /// back (`memory::must_read_back`).
    fn known(&self, at: u64, len: u64) -> bool;
    /// A written entry for `[at, at + len)`; None: every entry is taken.
    fn entry(&mut self, at: u64, len: u64) -> Option<ReadbackIndex>;
    /// Entry `index` and its staging go.
    fn release(&mut self, index: ReadbackIndex);
    /// Records harvest `epoch`'s readback list for `entries`: how each one's
    /// copy went. `Err`: no list could be recorded (no entry is copied).
    fn record(&mut self, epoch: u64, entries: &[ReadbackIndex]) -> Result<Vec<Copied>, String>;
}

/// The readback step of harvest `epoch` (the first card work it carries):
/// one written entry per range of `ranges` (the union of what was handed
/// over), split at [`Stage::piece`], copied mirror → staging by one list.
/// The entries read are added to `out` with this harvest's `through`
/// ([`through_of`]) and their tiles counted in flight. Returns ([`Step`])
/// what must be carried to the next harvest ([`carry`]): ranges with no entry
/// or no staging room now, or all of them when the list could not be recorded.
/// Nothing of a carried range is forced and its "last sent" is not touched.
/// Only a range that cannot be read back at all ([`Copied::Lost`]) is given
/// up (`Spine::resend`, counted `rb_not_ok`).
///
/// `taken`: for `memory::abandon` if this step panics, the ranges it took;
/// once it is over they are in `out`, in the returned ranges, or dealt with.
pub(super) fn read_back(
    s: &Spine,
    epoch: u64,
    ranges: &[(u64, u64)],
    stage: &mut impl Stage,
    out: &mut Vec<(ReadbackIndex, HarvestEpoch)>,
    taken: &mut Taken,
) -> Step {
    taken.ranges = ranges.to_vec();
    let mut lost: Vec<(u64, u64)> = Vec::new();
    let piece = (stage.piece() / TILE * TILE).max(TILE);
    let mut entries = Vec::new();
    let mut of = Vec::new();
    let mut carried: Vec<(u64, u64)> = Vec::new();
    for &(a, len) in ranges {
        if !stage.known(a, len) {
            instr::add(N::RbUnknown, 1);
            continue;
        }
        let end = a.saturating_add(len);
        let mut at = a;
        while at < end {
            let n = (end - at).min(piece);
            match stage.entry(at, n) {
                Some(i) => {
                    taken.entries.push(i);
                    entries.push(i);
                    of.push((at, n));
                    instr::add(N::RbEntries, 1);
                    instr::add(N::RbEntryBytes, n);
                }
                None => {
                    // (Counted: no entry left. It waits for one.)
                    instr::add(N::RbNoEntry, 1);
                    instr::add(N::RbNoEntryBytes, n);
                    carried.push((at, n));
                }
            }
            at += n;
        }
    }
    let got = match stage.record(epoch, &entries) {
        Ok(got) => got,
        Err(e) => {
            tracing::error!(error = e, entries = entries.len(), "harvest: readback list not recorded; its ranges are carried to the next harvest");
            vec![Copied::NoRoom; entries.len()]
        }
    };
    let through = through_of(epoch);
    for ((i, (a, len)), got) in entries.into_iter().zip(of).zip(got) {
        match got {
            Copied::Yes => {
                s.in_flight(a, len, true);
                out.push((i, through));
            }
            Copied::NoRoom => {
                taken.entries.retain(|&t| t != i);
                stage.release(i);
                carried.push((a, len));
            }
            Copied::Lost => {
                taken.entries.retain(|&t| t != i);
                stage.release(i);
                instr::add(N::RbNotOk, 1);
                instr::add(N::RbNotOkBytes, len);
                // resend: the range is no longer one wholly bound piece of
                // the mirror (a region went, or came back smaller, between
                // the send and now), so no copy can fetch the card's results
                // there and "last sent" cannot follow them: whole, from title
                // memory.
                s.resend(a, len, Src::NotOk);
                lost.push((a, len));
            }
        }
    }
    instr::add(N::RbCarried, carried.len() as u64);
    instr::add(N::RbCarriedBytes, carried.iter().map(|c| c.1).sum());
    taken.ranges.clear();
    Step { carried, lost }
}

/// What [`read_back`] could not read now.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Step {
    /// For the next harvest ([`carry`]); nothing forced.
    pub carried: Vec<(u64, u64)>,
    /// Given up (resent whole, counted `rb_not_ok`).
    pub lost: Vec<(u64, u64)>,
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

/// Tests that put ranges into the hand-over (one for the process) and take
/// them out again hold this, so that none takes another's.
#[cfg(test)]
pub(crate) static HAND_TEST: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::super::directory::RegionKind;
    use super::super::harvest::Staging;
    use super::super::harvest::tests::{FakeOs, apply, nothing, setup_in};
    use super::*;

    /// The card side of the readback step: real staging space, entries by
    /// number, and switches for what can fail.
    struct FakeStage {
        staging: Staging,
        piece: u64,
        /// By entry: its range and its staging place.
        entries: Vec<Option<(u64, u64, Option<u64>)>>,
        no_entries: bool,
        fail_list: bool,
        /// An entry at this address cannot be read back at all.
        lost: Option<u64>,
        lists: u32,
    }

    impl FakeStage {
        fn new(staging: u64, piece: u64) -> FakeStage {
            FakeStage { staging: Staging::new(staging), piece, entries: Vec::new(), no_entries: false, fail_list: false, lost: None, lists: 0 }
        }

        fn range(&self, i: ReadbackIndex) -> (u64, u64) {
            let e = self.entries[i.0 as usize].expect("a live entry");
            (e.0, e.1)
        }

        fn live(&self) -> usize {
            self.entries.iter().flatten().count()
        }
    }

    impl Stage for FakeStage {
        fn piece(&self) -> u64 {
            self.piece
        }

        fn known(&self, _at: u64, _len: u64) -> bool {
            true
        }

        fn entry(&mut self, at: u64, len: u64) -> Option<ReadbackIndex> {
            if self.no_entries {
                return None;
            }
            self.entries.push(Some((at, len, None)));
            Some(ReadbackIndex(self.entries.len() as u16 - 1))
        }

        fn release(&mut self, index: ReadbackIndex) {
            if let Some((_, len, Some(at))) = self.entries[index.0 as usize].take() {
                self.staging.free(at, len);
            }
        }

        fn record(&mut self, _epoch: u64, entries: &[ReadbackIndex]) -> Result<Vec<Copied>, String> {
            let mut got = Vec::new();
            for &i in entries {
                let e = self.entries[i.0 as usize].as_mut().expect("a live entry");
                if self.lost == Some(e.0) {
                    got.push(Copied::Lost);
                    continue;
                }
                match self.staging.alloc(e.1) {
                    Some(at) => {
                        e.2 = Some(at);
                        got.push(Copied::Yes);
                    }
                    None => got.push(Copied::NoRoom),
                }
            }
            if self.fail_list {
                // (As the card side: staging taken, then no list.)
                return Err("no list slot".into());
            }
            self.lists += u32::from(got.contains(&Copied::Yes));
            Ok(got)
        }
    }

    const BASE: u64 = 0x100_0000;

    /// A spine with `tiles` bound card tiles at [`BASE`], harvested once
    /// (so each keeps "last sent"), and the mirror after that harvest.
    fn card_tiles(scatter: bool, tiles: u64) -> (Spine, FakeOs, Mutex<super::super::harvest::Ring>, Vec<u8>, Vec<u8>) {
        let (s, mut os, ring, mut mem) = setup_in(scatter);
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(BASE, tiles * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, tiles);
        s.card_writes(BASE, tiles * TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        (s, os, ring, mem, mirror)
    }

    /// Task 1 of 2.8b: a written range that finds no staging room is carried:
    /// no tile forced, "last sent" untouched, nothing sent for it; the next
    /// harvest reads it back with its own `through`, and the card's bytes
    /// land.
    #[test]
    fn a_range_with_no_staging_room_is_carried_and_read_at_the_next_harvest() {
        let (s, mut os, ring, mut mem, mut mirror) = card_tiles(false, 1);
        // A batch sent after harvest 1 writes 8..12 on the card.
        mirror[8..12].copy_from_slice(&[9; 4]);
        let range = (BASE + 8, 4u64);
        let mut stage = FakeStage::new(TILE, TILE);
        let hog = stage.staging.alloc(TILE).expect("all of the staging");
        let sent_before = s.last_sent(BASE).expect("a card tile with last sent");
        let (mut out, mut taken) = (Vec::new(), Taken::default());
        let step = read_back(&s, 2, &[range], &mut stage, &mut out, &mut taken);
        assert_eq!(step, Step { carried: vec![range], lost: vec![] }, "carried, not given up");
        assert!(out.is_empty(), "no entry of harvest 2");
        assert!(!s.is_forced(BASE), "nothing forced");
        assert_eq!(s.last_sent(BASE).unwrap(), sent_before, "last sent untouched");
        assert_eq!(stage.live(), 0, "the entry it could not copy is released");
        assert!(taken.ranges.is_empty() && taken.entries.is_empty(), "nothing left for an abandon to resend");
        // Harvest 2's own diff: the title wrote nothing, so nothing goes up
        // (not the tile whole), and the card's bytes stay in the mirror.
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(nothing(&p), "nothing sent for a carried range");
        assert_eq!((p.whole_forced, p.counts.card_first), (0, 0));
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[8..12], [9; 4]);
        // Room again: harvest 3 takes the carried range.
        stage.staging.free(hog, TILE);
        let step = read_back(&s, 3, &step.carried, &mut stage, &mut out, &mut taken);
        assert_eq!(step, Step::default());
        assert_eq!(out.len(), 1);
        assert_eq!((stage.range(out[0].0), out[0].1), (range, HarvestEpoch(2)), "read by harvest 3, through harvest 2");
        assert!(s.is_in_flight(BASE), "in flight until it lands");
        assert_eq!(stage.lists, 1);
        // Its landing: the card's bytes reach title memory and "last sent".
        let back = mirror[8..12].to_vec();
        let stored = s.land(BASE + 8, &back, out[0].1.0, |a, b| os.write(a, b));
        assert_eq!(stored, 4);
        assert_eq!(os.mem[&BASE][8..12], [9; 4]);
        assert!(nothing(&s.harvest(3, &mut os, &ring, &mut mem, || false)), "the landing's store goes nowhere");
    }

    /// No entry left, or no list recorded: carried all the same, with the
    /// staging the entries took given back. Only a range that cannot be read
    /// back at all is given up (whole, from title memory).
    #[test]
    fn only_a_range_that_cannot_be_read_at_all_is_resent() {
        let (s, _os, _ring, _mem, _mirror) = card_tiles(false, 3);
        let ranges = [(BASE + 8, 4u64), (BASE + TILE, 16), (BASE + 2 * TILE + 100, 8)];
        let mut stage = FakeStage::new(4 * TILE, TILE);
        let (mut out, mut taken) = (Vec::new(), Taken::default());
        // The list cannot be recorded.
        stage.fail_list = true;
        let step = read_back(&s, 2, &ranges, &mut stage, &mut out, &mut taken);
        assert_eq!(step, Step { carried: ranges.to_vec(), lost: vec![] });
        assert!(out.is_empty() && stage.live() == 0);
        assert_eq!(stage.staging.free_bytes(), 4 * TILE, "their staging came back");
        stage.fail_list = false;
        // No entry left.
        stage.no_entries = true;
        let step = read_back(&s, 3, &ranges, &mut stage, &mut out, &mut taken);
        assert_eq!(step, Step { carried: ranges.to_vec(), lost: vec![] });
        stage.no_entries = false;
        for k in 0..3 {
            assert!(!s.is_forced(BASE + k * TILE), "nothing forced for a carried range");
        }
        // One of them is no longer mirrored as one piece: that one alone is given up.
        stage.lost = Some(BASE + TILE);
        let step = read_back(&s, 4, &ranges, &mut stage, &mut out, &mut taken);
        assert_eq!(step, Step { carried: vec![], lost: vec![ranges[1]] });
        assert_eq!(out.iter().map(|&(i, t)| (stage.range(i), t)).collect::<Vec<_>>(), vec![(ranges[0], HarvestEpoch(3)), (ranges[2], HarvestEpoch(3))]);
        assert!(s.is_forced(BASE + TILE) && s.last_sent(BASE + TILE).is_none(), "whole, with last sent taken again");
        assert!(!s.is_forced(BASE) && !s.is_forced(BASE + 2 * TILE));
        assert!(s.last_sent(BASE).is_some() && s.last_sent(BASE + 2 * TILE).is_some());
    }

    /// A range over the staging's piece size is split into entries that
    /// fit; each fares on its own (here the last finds no room and is
    /// carried).
    #[test]
    fn a_range_over_the_piece_size_is_split() {
        let (s, _os, _ring, _mem, _mirror) = card_tiles(false, 6);
        // 5 tiles less 200 bytes, off a tile's start; pieces of 2 tiles
        // (a piece size is taken in whole tiles: 2 tiles and a bit is 2).
        let range = (BASE + 100, 5 * TILE - 200);
        let mut stage = FakeStage::new(4 * TILE, 2 * TILE + 5);
        let (mut out, mut taken) = (Vec::new(), Taken::default());
        let step = read_back(&s, 2, &[range], &mut stage, &mut out, &mut taken);
        let read: Vec<(u64, u64)> = out.iter().map(|&(i, _)| stage.range(i)).collect();
        assert_eq!(read, vec![(BASE + 100, 2 * TILE), (BASE + 100 + 2 * TILE, 2 * TILE)], "two pieces fit the staging");
        assert_eq!(step, Step { carried: vec![(BASE + 100 + 4 * TILE, TILE - 200)], lost: vec![] }, "the third waits");
        assert!(out.iter().all(|&(_, t)| t == HarvestEpoch(1)));
        // Together they are the range, each byte once.
        let mut all = read.clone();
        all.extend(&step.carried);
        assert_eq!(all[0].0, range.0);
        assert!(all.windows(2).all(|w| w[0].0 + w[0].1 == w[1].0));
        assert_eq!(all.iter().map(|p| p.1).sum::<u64>(), range.1);
        assert!(all.iter().all(|p| p.1 <= 2 * TILE));
        // The first piece lands and goes; the carried one is read next.
        stage.release(out[0].0);
        let step = read_back(&s, 3, &step.carried, &mut stage, &mut out, &mut taken);
        assert_eq!(step, Step::default());
        assert_eq!((stage.range(out[2].0), out[2].1), ((BASE + 100 + 4 * TILE, TILE - 200), HarvestEpoch(2)));
        // A range no longer than a piece is one entry, as before.
        let mut stage = FakeStage::new(4 * TILE, 2 * TILE);
        let mut out = Vec::new();
        read_back(&s, 4, &[(BASE + 7, 2 * TILE)], &mut stage, &mut out, &mut taken);
        assert_eq!(out.iter().map(|&(i, _)| stage.range(i)).collect::<Vec<_>>(), vec![(BASE + 7, 2 * TILE)]);
    }

    /// One readback step that finds no room for `range` (as harvest `epoch`'s).
    fn carried_once(s: &Spine, stage: &mut FakeStage, epoch: u64, range: (u64, u64)) {
        let all = stage.staging.free_bytes();
        let hog = stage.staging.alloc(all).expect("all that is free, in one piece");
        assert_eq!(stage.staging.free_bytes(), 0);
        let (mut out, mut taken) = (Vec::new(), Taken::default());
        let step = read_back(s, epoch, &[range], stage, &mut out, &mut taken);
        assert_eq!(step, Step { carried: vec![range], lost: vec![] });
        assert!(out.is_empty());
        stage.staging.free(hog, all);
    }

    /// The landing tests' cases with one carry in between (copies, then
    /// scatter records): the batch's range finds no room at harvest 2 and is
    /// read by harvest 3. Title stores made meanwhile are kept, whichever
    /// harvest sent them; only the card's bytes land; a later store of the
    /// old value still goes up.
    #[test]
    fn the_landing_of_a_carried_range_keeps_title_stores_made_meanwhile() {
        for scatter in [false, true] {
            let (s, mut os, ring, mut mem, mut mirror) = card_tiles(scatter, 1);
            let mut stage = FakeStage::new(2 * TILE, TILE);
            let range = (BASE, TILE);
            // Batch A (sent after harvest 1) writes 8..12 on the card.
            mirror[8..12].copy_from_slice(&[9; 4]);
            // Harvest 2: no room for A's range. The title stores 100..104,
            // and harvest 2 sends it.
            carried_once(&s, &mut stage, 2, range);
            os.write(BASE + 100, &[7; 4]);
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            assert_eq!(p.copies.len() as u64 + p.records(), 1, "exactly the title's run, scatter {scatter}");
            apply(&mut mirror, &mem, &p);
            assert_eq!((&mirror[8..12], &mirror[100..104]), (&[9u8; 4][..], &[7u8; 4][..]), "the card's bytes wait in the mirror");
            // Harvest 3 reads the range back (after harvest 2's sync, before its own).
            let (mut out, mut taken) = (Vec::new(), Taken::default());
            assert_eq!(read_back(&s, 3, &[range], &mut stage, &mut out, &mut taken), Step::default());
            let through = out[0].1;
            assert_eq!(through, HarvestEpoch(2));
            let back = mirror[..TILE as usize].to_vec();
            // The title stores 200..204 after that copy; harvest 3 sends it
            // before the landing.
            os.write(BASE + 200, &[5; 4]);
            let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
            apply(&mut mirror, &mem, &p);
            // The landing: only the card's bytes.
            let stored = s.land(BASE, &back, through.0, |a, b| os.write(a, b));
            assert_eq!(stored, 4, "only the card's bytes, scatter {scatter}");
            let title = os.mem[&BASE].clone();
            assert_eq!(title[8..12], [9; 4], "the card's bytes landed");
            assert_eq!(title[100..104], [7; 4], "the store sent while the range was carried is kept");
            assert_eq!(title[200..204], [5; 4], "the store sent after the readback is kept");
            assert!(nothing(&s.harvest(4, &mut os, &ring, &mut mem, || false)), "last sent agrees with the mirror");
            assert_eq!(mirror[..TILE as usize], title[..], "mirror and title memory agree, every byte");
            // And a later same-value store still goes up.
            os.write(BASE + 8, &[0; 4]);
            let p = s.harvest(5, &mut os, &ring, &mut mem, || false);
            apply(&mut mirror, &mem, &p);
            assert_eq!(mirror[8..12], [0; 4]);
        }
    }

    /// A byte the card wrote and the title stored while its range was
    /// carried: the title's store went up over it (harvest 2), the readback
    /// (harvest 3) sees the title's byte, and it is the title's everywhere.
    #[test]
    fn a_byte_both_wrote_while_its_range_was_carried_ends_as_the_titles() {
        for scatter in [false, true] {
            let (s, mut os, ring, mut mem, mut mirror) = card_tiles(scatter, 1);
            let mut stage = FakeStage::new(2 * TILE, TILE);
            let range = (BASE, TILE);
            mirror[20] = 9;
            mirror[40] = 4;
            carried_once(&s, &mut stage, 2, range);
            os.write(BASE + 20, &[7]);
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            apply(&mut mirror, &mem, &p);
            let (mut out, mut taken) = (Vec::new(), Taken::default());
            read_back(&s, 3, &[range], &mut stage, &mut out, &mut taken);
            let back = mirror[..TILE as usize].to_vec();
            let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
            apply(&mut mirror, &mem, &p);
            assert_eq!(s.land(BASE, &back, out[0].1.0, |a, b| os.write(a, b)), 1, "the card's other byte alone");
            assert_eq!((os.mem[&BASE][20], mirror[20]), (7, 7), "title and mirror agree on the title's");
            assert_eq!((os.mem[&BASE][40], mirror[40]), (4, 4), "the card's other byte landed");
            assert!(nothing(&s.harvest(4, &mut os, &ring, &mut mem, || false)));
        }
    }

    /// A carried range goes back into the hand-over: its tiles count as in
    /// flight until a harvest takes it again.
    #[test]
    fn a_carried_range_waits_in_the_hand_over() {
        let _alone = HAND_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let range = (0x7_6600_0000u64 + 40, 8u64);
        carry(Vec::new());
        carry(vec![range]);
        assert!(pending_tiles().contains(&0x7_6600_0000), "in flight while it waits");
        let taken = take_handed();
        assert!(union(&taken).contains(&range), "the next harvest's readback step takes it");
        // (Anything else handed meanwhile is given back.)
        handed(taken.into_iter().filter(|r| !r.contains(&range)));
        assert!(!pending_tiles().contains(&0x7_6600_0000));
    }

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
