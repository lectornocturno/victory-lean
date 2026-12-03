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
//!   merged, so each stays in one region). It records **one** readback list
//!   as the **first** card work of its harvest, ahead of its own sync list:
//!   a written entry per range, copied mirror → staging whole; or, with the
//!   card-side compare on (`VICTORY_COMPARE`, [`super::compare`]), **one
//!   entry for a compare set** ([`Stage::set_entry`]) that stands for the
//!   parts of all the ranges on card tiles with a ready slot of the
//!   reference: the list then compares those tiles' blocks with the
//!   reference on the card and copies only the blocks found changed (the
//!   compare's out buffer) to staging; the parts on other tiles are still
//!   read back whole. On the one host queue that list runs after the
//!   batches that wrote and before any sync list of this harvest or later
//!   ones changes mirror bytes.
//! - **A compare set's landing** ([`land_set`]): each block found lands
//!   whole, like a written entry's bytes (only what differs from "last
//!   sent" as it was at `through` is stored). If more blocks differed than
//!   the out buffer took (an **overflow**), the blocks not taken stayed
//!   different in the reference: the set's ranges are carried, the next
//!   harvest compares them again and its cap is at least what the card
//!   reported. shortcut: the results in the blocks not taken land a harvest
//!   later (or later still, a ceiling at a time, when more differ than the
//!   out buffer holds; ledger: `land_set`).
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
//!   readback per piece. If no batch follows, the line asks a harvest behind
//!   a batch that wrote and sends that harvest's readbacks alone
//!   (`line::order`), so they land without the title's next submission.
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
//!   **Who asks for the harvest that takes a carried range** (2.8b review
//!   2: before, only the title's next submission did): when a batch's
//!   harvest entries have landed (their staging room is back; a compare
//!   that overflowed has just carried its ranges) the landing thread says
//!   so ([`entries_landed`]), and the line, in a look that sends nothing
//!   and with no submission waiting, asks a harvest for them
//!   ([`carried_wants_harvest`]): once per such landing, so a range that
//!   still finds no room does not keep the harvest worker turning. Still
//!   waiting for the next submission: a range carried when no harvest entry
//!   is out to land (no entry left, or a list that could not be recorded).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::compare;
use super::harvest::Spine;
use super::instr::{self, N, Src};
use super::{HarvestEpoch, ReadbackIndex, TILE, Taken};

/// Written ranges of batches sent since the last harvest took them, each
/// set with its ticket ([`Results`]), and which batches' results have
/// reached title memory.
static HANDED: Mutex<Hand> = Mutex::new(Hand { sets: Vec::new(), results: Results::new() });

pub(crate) struct Hand {
    sets: Vec<(u64, Arc<Vec<(u64, u64)>>)>,
    results: Results,
}

impl Hand {
    #[cfg(test)]
    pub(crate) const fn new() -> Hand {
        Hand { sets: Vec::new(), results: Results::new() }
    }

    /// One batch's written ranges: one ticket for all of them, if any.
    pub(crate) fn hand_over(&mut self, ranges: impl IntoIterator<Item = Arc<Vec<(u64, u64)>>>) {
        let sets: Vec<_> = ranges.into_iter().filter(|r| !r.is_empty()).collect();
        if sets.is_empty() {
            return;
        }
        // (Each set holds its ticket once: a take lets go once a set.)
        let ticket = self.results.handed(sets.len() as u32);
        self.sets.extend(sets.into_iter().map(|r| (ticket, r)));
    }

    /// Everything handed over, taken by harvest `epoch` with its tickets.
    pub(crate) fn take(&mut self, epoch: u64) -> Vec<Arc<Vec<(u64, u64)>>> {
        let sets = std::mem::take(&mut self.sets);
        self.results.taken(epoch, sets.iter().map(|&(t, _)| t));
        sets.into_iter().map(|(_, r)| r).collect()
    }

    /// Ranges carried back: under the lowest open ticket.
    pub(crate) fn carry(&mut self, ranges: Vec<(u64, u64)>) {
        let ticket = self.results.carried();
        self.sets.push((ticket, Arc::new(ranges)));
    }

    pub(crate) fn results(&mut self) -> &mut Results {
        &mut self.results
    }
}

fn hand() -> std::sync::MutexGuard<'static, Hand> {
    HANDED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the hand-over's lock is taken right now (a look by the watch).
pub(crate) fn busy() -> bool {
    super::held::busy(&HANDED)
}

/// The line sent pieces that wrote `ranges` (submit thread: `Arc` clones).
/// They are one batch: one ticket ([`Results`]) if any range is there.
pub fn handed(ranges: impl IntoIterator<Item = Arc<Vec<(u64, u64)>>>) {
    let mut h = hand();
    h.hand_over(ranges);
    publish(&h);
}

/// The tiles of ranges handed over and not yet taken by a harvest: a
/// write in flight from its send (the harvest's join must not touch them).
pub(crate) fn pending_tiles() -> std::collections::HashSet<u64> {
    let h = hand();
    let mut out = std::collections::HashSet::new();
    for (_, set) in h.sets.iter() {
        for &(at, len) in set.iter() {
            for t in InFlight::span(at, len) {
                out.insert(t * TILE);
            }
        }
    }
    out
}

/// Everything handed over since the last take (tests; the worker uses
/// [`take_handed_at`]).
pub(crate) fn take_handed() -> Vec<Arc<Vec<(u64, u64)>>> {
    take_handed_at(0)
}

/// Everything handed over since the last take, by harvest `epoch` (the
/// harvest worker): its batches' results are this harvest's to land
/// ([`Results::taken`]).
pub(crate) fn take_handed_at(epoch: u64) -> Vec<Arc<Vec<(u64, u64)>>> {
    let mut h = hand();
    // (Whatever was carried is in this harvest's hands now.)
    CARRIED.store(false, Ordering::Release);
    AGAIN.store(false, Ordering::Release);
    let taken = h.take(epoch);
    publish(&h);
    taken
}

/// [`take_handed`] for a readback step recorded on a helper beside steps
/// 1-2 (2.8g): until [`step_done`], a landing counts as if ranges were
/// carried ([`entries_landed`]), since the step may carry some only at its
/// end, long after the take.
pub(crate) fn take_handed_beside(epoch: u64) -> Vec<Arc<Vec<(u64, u64)>>> {
    let taken = take_handed_at(epoch);
    STEP.store(true, Ordering::Release);
    taken
}

/// The readback step begun by [`take_handed_beside`] is over (its carry done).
pub(crate) fn step_done() {
    STEP.store(false, Ordering::Release);
}

/// A readback step on a helper is under way ([`take_handed_beside`]).
static STEP: AtomicBool = AtomicBool::new(false);

/// Ranges a harvest could not read back now ([`read_back`]), or whose
/// compare overflowed ([`land_set`]): back into the hand-over, for the next
/// harvest's readback step. Until then their tiles count as in flight
/// ([`pending_tiles`]).
pub(crate) fn carry(ranges: Vec<(u64, u64)>) {
    if !ranges.is_empty() {
        let mut h = hand();
        // (Their batches' results have not landed: the carry keeps them open.)
        h.carry(ranges);
        publish(&h);
        CARRIED.store(true, Ordering::Release);
    }
}

/// Whether carried ranges lie in the hand-over now (C10: the line asks a
/// harvest for them while a signal is held).
pub(crate) fn carried_now() -> bool {
    CARRIED.load(Ordering::Acquire)
}

/// Carried ranges lie in the hand-over ([`carry`]; until a harvest takes
/// them).
static CARRIED: AtomicBool = AtomicBool::new(false);
/// A landing came since they were carried ([`entries_landed`]): the harvest
/// that tries them again has something new to find.
static AGAIN: AtomicBool = AtomicBool::new(false);

/// The landing thread, once a batch's harvest readback entries have landed
/// and been released (`line::landing`): if ranges are carried, a harvest for
/// them is worth asking now. Their staging room has come back (a range
/// carried for want of room), or their set has just overflowed and been
/// carried by this very landing (the blocks left wait in the mirror).
/// Nothing is asked here: the line does, when it has nothing else coming
/// ([`carried_wants_harvest`]).
pub(crate) fn entries_landed() {
    if CARRIED.load(Ordering::Acquire) || STEP.load(Ordering::Acquire) {
        AGAIN.store(true, Ordering::Release);
    }
}

/// The line, in a look that sent nothing and with no submission waiting
/// (`line::order`): whether to ask for a harvest for the carried ranges, as
/// it does behind a batch that wrote. True once per landing that came while
/// ranges were carried: a harvest that carries them again is not asked for
/// again until the next landing, so a range that finds no room does not
/// keep the harvest worker turning. (When a submission waits, its own
/// harvest takes the carried ranges, and [`take_handed`] clears this.)
///
/// What still waits for the title's next submission: a range carried with
/// no landing to come (no entry left, or a readback list that could not be
/// recorded, while no harvest entry is out).
pub(crate) fn carried_wants_harvest() -> bool {
    AGAIN.swap(false, Ordering::AcqRel) && CARRIED.load(Ordering::Acquire)
}

/// C10, results before signals: which sent batches' card results have
/// reached title memory. A batch that wrote gets a **ticket** when the line
/// hands its ranges over ([`handed`]); the ticket stays open until the
/// readback of every one of its ranges has landed:
/// - the harvest that takes the ranges ([`take_handed_at`]) holds the
///   ticket; once the batch that took that harvest's card work has landed
///   its readback entries (`Landing::Harvested`, [`results_landed`]), or the
///   harvest made no entry at all ([`results_resolved`]: nothing of it
///   lands), the take lets go of it;
/// - a range carried to a later harvest ([`carry`]: no room, or a compare's
///   overflow) opens the **lowest open ticket** again, which is at most its
///   own batch's (whose take is not let go before the carry), until a take
///   of it lets go in turn.
///
/// [`Results::upto`]: every ticket at or below it has its results in title
/// memory. The landing holds a batch's signals until `upto` reaches the
/// tickets issued when they were put (`line::landing`, `VICTORY_RESULTS_FIRST`).
#[derive(Debug, Default)]
pub(crate) struct Results {
    issued: u64,
    /// Open tickets: how many holders (a hand-over set, a take, a carry) each has.
    open: std::collections::BTreeMap<u64, u32>,
    /// Harvest epoch -> the tickets its take holds.
    takes: std::collections::BTreeMap<u64, Vec<u64>>,
}

impl Results {
    pub(crate) const fn new() -> Results {
        Results { issued: 0, open: std::collections::BTreeMap::new(), takes: std::collections::BTreeMap::new() }
    }

    /// A batch's ranges handed over in `sets` sets: its ticket, open once a
    /// set (each set is let go once, by the take that took it).
    pub(crate) fn handed(&mut self, sets: u32) -> u64 {
        self.issued += 1;
        *self.open.entry(self.issued).or_default() += sets.max(1);
        self.issued
    }

    /// Ranges carried back into the hand-over: the ticket they go under (the
    /// lowest open one), opened once more.
    pub(crate) fn carried(&mut self) -> u64 {
        let t = self.open.keys().next().copied().unwrap_or(self.issued);
        *self.open.entry(t).or_default() += 1;
        t
    }

    /// Harvest `epoch` took sets of these tickets (each set's hold moves to
    /// the take).
    pub(crate) fn taken(&mut self, epoch: u64, tickets: impl IntoIterator<Item = u64>) {
        let t: Vec<u64> = tickets.into_iter().collect();
        if !t.is_empty() {
            self.takes.entry(epoch).or_default().extend(t);
        }
    }

    fn close(&mut self, tickets: Vec<u64>) {
        for t in tickets {
            if let std::collections::btree_map::Entry::Occupied(mut e) = self.open.entry(t) {
                *e.get_mut() -= 1;
                if *e.get() == 0 {
                    e.remove();
                }
            }
        }
    }

    /// The batch that took harvests up to `epoch` landed their readback
    /// entries: their takes let go.
    pub(crate) fn landed(&mut self, epoch: u64) {
        let rest = self.takes.split_off(&(epoch + 1));
        let done = std::mem::replace(&mut self.takes, rest);
        for (_, t) in done {
            self.close(t);
        }
    }

    /// Harvest `epoch` made no readback entry (nothing it took lands later;
    /// what it carried is open again under its own hold): its take lets go.
    pub(crate) fn resolved(&mut self, epoch: u64) {
        if let Some(t) = self.takes.remove(&epoch) {
            self.close(t);
        }
    }

    /// Tickets issued so far.
    pub(crate) fn issued(&self) -> u64 {
        self.issued
    }

    /// Every ticket at or below this has its results in title memory.
    pub(crate) fn upto(&self) -> u64 {
        self.open.keys().next().map_or(self.issued, |&t| t.saturating_sub(1))
    }
}

/// [`Results::upto`] of the hand-over, kept for readers with no lock.
static UPTO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// [`Results::issued`] of the hand-over, for readers with no lock.
static ISSUED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn publish(h: &Hand) -> bool {
    ISSUED.store(h.results.issued(), Ordering::Release);
    let upto = h.results.upto();
    UPTO.swap(upto, Ordering::AcqRel) != upto
}

/// Tickets issued so far (the line, when it puts a landing: the batches
/// its signals must wait for).
pub(crate) fn results_issued() -> u64 {
    ISSUED.load(Ordering::Acquire)
}

/// Every batch up to this ticket has its results in title memory.
pub(crate) fn results_upto() -> u64 {
    UPTO.load(Ordering::Acquire)
}

/// The landing thread, at `Landing::Harvested(epoch)` (after the batch's
/// readback entries landed): takes up to `epoch` let go.
pub(crate) fn results_landed(epoch: u64) {
    if !crate::line::landing::results_first() {
        return;
    }
    let mut h = hand();
    h.results.landed(epoch);
    publish(&h);
}

/// The harvest worker: harvest `epoch` was made with no readback entry
/// (nothing to land, or it died): its take lets go. Off the landing thread,
/// so the landing is woken if that moved [`results_upto`].
pub(crate) fn results_resolved(epoch: u64) {
    if !crate::line::landing::results_first() {
        return;
    }
    let moved = {
        let mut h = hand();
        h.results.resolved(epoch);
        publish(&h)
    };
    if moved {
        crate::line::landing::results_moved();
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
    /// Whether the card side compares (`VICTORY_COMPARE`): then the parts of
    /// the ranges on tiles with a ready slot of the reference go into one
    /// compare set ([`set_entry`](Self::set_entry)) and only the rest is
    /// read back whole.
    fn compares(&self) -> bool {
        false
    }
    /// A written entry for a harvest's compare set (its staging is the
    /// compare's out buffer, copied by the same list: [`record`](Self::record)
    /// knows the entry is a set); None: every entry is taken.
    fn set_entry(&mut self, set: compare::Set) -> Option<ReadbackIndex> {
        let _ = set;
        None
    }
}

/// The landing of a compare set's out buffer `out` (`readback::land`): the
/// blocks the card found land whole (`Spine::land_compared`). When more
/// differed than the buffer took (an **overflow**: the blocks not taken were
/// left different in the reference), the set's ranges are carried
/// ([`carry`]): the next harvest compares them again, with its own
/// `through`.
///
/// **A buffer that cannot be trusted** (it cannot be read at all, or it
/// names blocks outside its set; neither comes from a sound pass, and
/// `Card::record_readbacks` refuses a staging piece of the wrong size) is
/// not carried: the card set `R := mirror` for every block it reported, so
/// a second compare of the same ranges would find nothing there, and the
/// card's results in those blocks, which the buffer failed to name, would
/// stay in the mirror and never reach title memory or "last sent". They are
/// unknowable, on any tile of the set: the set's ranges are **resent**
/// (`Spine::resend`: "last sent" dropped, each tile's slot not ready, the
/// tiles sent whole from title memory at the next harvest; counted
/// `compare_lost`), as for any range whose readback is lost.
pub(crate) fn land_set(s: &Spine, set: &compare::Set, out: &[u8], after: u64, store: impl FnMut(u64, &[u8], bool)) -> SetLanded {
    land_set_with(s, set, out, after, store)
}

/// [`land_set`] into any [`super::harvest::Store`].
pub(crate) fn land_set_with(s: &Spine, set: &compare::Set, out: &[u8], after: u64, store: impl super::harvest::Store) -> SetLanded {
    let lost = |why: &str| {
        for &(a, len) in &set.ranges {
            // resend: the reference took these blocks' card results and the
            // buffer that should name them cannot be trusted. shortcut: the
            // card results on the set's tiles are lost (ledger: guards).
            s.resend(a, len, Src::CompareLost);
        }
        tracing::error!(why, ranges = set.ranges.len(), bytes = set.ranges.iter().map(|r| r.1).sum::<u64>(), "readback: a compare's out buffer cannot be trusted; the card results it took are lost and its ranges go up whole from title memory");
    };
    match s.land_compared_with(set, out, after, store) {
        Ok(c) if c.decoded.bad != 0 => {
            // (What it did name soundly has landed; the rest is not known.)
            lost("it names blocks outside its set");
            SetLanded {
                stored: c.landing.stored,
                no_sent: c.landing.no_sent,
                whole_undo: c.landing.whole_undo,
                found: u64::from(c.decoded.count),
                taken: u64::from(c.decoded.taken),
                left: u64::from(c.decoded.left()),
                overflow: c.decoded.overflow(),
                lost: true,
            }
        }
        Ok(c) => {
            let overflow = c.decoded.overflow();
            if overflow {
                // The carry first, then what the cap rule owes it: the set
                // that takes the carried ranges is the one that gets a cap
                // of at least this count, and takes everything left in one go.
                carry(set.ranges.clone());
                s.compare_owes(c.decoded.count);
            }
            SetLanded {
                stored: c.landing.stored,
                no_sent: c.landing.no_sent,
                whole_undo: c.landing.whole_undo,
                found: u64::from(c.decoded.count),
                taken: u64::from(c.decoded.taken),
                left: u64::from(c.decoded.left()),
                overflow,
                lost: false,
            }
        }
        Err(e) => {
            lost(&e);
            SetLanded { lost: true, ..SetLanded::default() }
        }
    }
}

/// What [`land_set`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SetLanded {
    /// Bytes stored into title memory; bytes not stored for want of "last
    /// sent" and on tiles sent whole since (`harvest::Landing`).
    pub stored: u64,
    pub no_sent: u64,
    pub whole_undo: u64,
    /// Blocks the card found different (taken or not: a block not taken is
    /// found again by a later compare and counted here again).
    pub found: u64,
    /// Of them, the blocks whose bytes came back (`compare_blocks_found`),
    /// and those left different in the reference for a later compare
    /// (`compare_blocks_overflowed`).
    pub taken: u64,
    pub left: u64,
    /// More blocks differed than the buffer took: the ranges were carried
    /// (compared again by the next harvest), unless `lost`.
    pub overflow: bool,
    /// The buffer could not be trusted: the ranges were resent (whole, from
    /// title memory), not carried.
    pub lost: bool,
}

/// The readback step of harvest `epoch` (the first card work it carries):
/// one written entry per range of `ranges` (the union of what was handed
/// over), split at [`Stage::piece`], copied mirror → staging by one list;
/// with the compare on ([`Stage::compares`]), one entry for the compare set
/// of the parts on tiles with a ready slot, and whole entries for the rest.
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
    // By entry: the ranges it reads back (one, or a compare set's).
    let mut of: Vec<Vec<(u64, u64)>> = Vec::new();
    let mut carried: Vec<(u64, u64)> = Vec::new();
    let compares = stage.compares();
    // What goes to the card-side compare: pieces on tiles with a ready
    // slot, and those parts as ranges.
    let mut pieces: Vec<compare::Piece> = Vec::new();
    let mut compared: Vec<(u64, u64)> = Vec::new();
    let mut whole: Vec<(u64, u64)> = Vec::new();
    for &(a, len) in ranges {
        if !stage.known(a, len) {
            instr::add(N::RbUnknown, 1);
            continue;
        }
        whole.clear();
        if compares {
            s.compare_split(epoch, a, len, &mut whole, &mut pieces, &mut compared);
            instr::add(N::RbNorefBytes, whole.iter().map(|w| w.1).sum());
        } else {
            whole.push((a, len));
        }
        for &(a, len) in &whole {
            let end = a.saturating_add(len);
            let mut at = a;
            while at < end {
                let n = (end - at).min(piece);
                match stage.entry(at, n) {
                    Some(i) => {
                        taken.entries.push(i);
                        entries.push(i);
                        of.push(vec![(at, n)]);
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
    }
    // The compare set: one entry for all of it (a block is in one entry of
    // the set, however many ranges touch it: `compare::Set::new`).
    let mut counted = None;
    if !pieces.is_empty() {
        let set = s.compare_set(&pieces, compared.clone());
        let (bytes, out) = (set.bytes(), set.out_len());
        let tiles = s.compared_tiles(epoch, &set);
        // (One dispatch a mirror window with entries: the find passes.)
        let passes = set.dispatches.iter().filter(|d| d.count != 0).count() as u64;
        let (pairs, keyed) = (set.pairs, set.keyed);
        match stage.set_entry(set) {
            Some(i) => {
                if pairs {
                    // (Merge mode: the find's copy to staging, and whether its size came by key.)
                    crate::budget::add(crate::budget::Counter::FindOutBytes, out);
                    crate::budget::add(crate::budget::Counter::FindKeyed, u64::from(keyed));
                }
                taken.entries.push(i);
                entries.push(i);
                of.push(compared);
                counted = Some((i, bytes, tiles, passes));
                instr::add(N::RbEntries, 1);
                instr::add(N::RbEntryBytes, out);
            }
            None => {
                instr::add(N::RbNoEntry, 1);
                instr::add(N::RbNoEntryBytes, compared.iter().map(|c| c.1).sum());
                carried.extend(compared);
            }
        }
    }
    let got = match stage.record(epoch, &entries) {
        Ok(got) => got,
        Err(e) => {
            // At most once a second, with the count since the last line:
            // while the condition lasts (every list slot in flight, say)
            // this is every harvest, about 30 a frame, on the worker every
            // batch waits for (2.8b review 2).
            static T: super::Rare = super::Rare::new();
            if let Some(n) = T.now() {
                tracing::error!(error = e, entries = entries.len(), times = n, "harvest: readback list not recorded; its ranges are carried to the next harvest");
            }
            vec![Copied::NoRoom; entries.len()]
        }
    };
    let through = through_of(epoch);
    for ((i, ranges), got) in entries.into_iter().zip(of).zip(got) {
        match got {
            Copied::Yes => {
                for &(a, len) in &ranges {
                    s.in_flight(a, len, true);
                }
                if let Some((_, bytes, (tiles, again), passes)) = counted.filter(|c| c.0 == i) {
                    // (Counted for a compare whose list goes.) The compare's
                    // dispatches are find passes: the invariant counter must
                    // not read 0 while they run (mandate item 1; the PM
                    // approved this pass, and the budget line says so).
                    crate::budget::add(crate::budget::Counter::FindPasses, passes);
                    crate::budget::add(crate::budget::Counter::CompareBytes, bytes);
                    crate::budget::add(crate::budget::Counter::CompareTiles, tiles);
                    crate::budget::add(crate::budget::Counter::CompareTilesAgain, again);
                }
                out.push((i, through));
            }
            Copied::NoRoom => {
                taken.entries.retain(|&t| t != i);
                stage.release(i);
                carried.extend(ranges);
            }
            Copied::Lost => {
                taken.entries.retain(|&t| t != i);
                stage.release(i);
                for (a, len) in ranges {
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
    use super::super::harvest::tests::{FakeCard, FakeOs, Mode, all_modes, apply, nothing, setup_in, setup_mode};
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
        /// The card side compares; the sets of its set entries, by entry.
        compare: bool,
        sets: HashMap<u16, compare::Set>,
    }

    impl FakeStage {
        fn new(staging: u64, piece: u64) -> FakeStage {
            FakeStage {
                staging: Staging::new(staging),
                piece,
                entries: Vec::new(),
                no_entries: false,
                fail_list: false,
                lost: None,
                lists: 0,
                compare: false,
                sets: HashMap::new(),
            }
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

        fn compares(&self) -> bool {
            self.compare
        }

        fn set_entry(&mut self, set: compare::Set) -> Option<ReadbackIndex> {
            if self.no_entries {
                return None;
            }
            // (As the card side: the entry's length is its out buffer's.)
            self.entries.push(Some((set.ranges[0].0, set.out_len(), None)));
            let i = self.entries.len() as u16 - 1;
            self.sets.insert(i, set);
            Some(ReadbackIndex(i))
        }

        fn release(&mut self, index: ReadbackIndex) {
            self.sets.remove(&index.0);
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

    /// [`card_tiles`] in a [`Mode`], with the card (mirror and reference).
    fn card_tiles_in(mode: Mode, tiles: u64) -> (Spine, FakeOs, Mutex<super::super::harvest::Ring>, Vec<u8>, FakeCard) {
        let (s, mut os, ring, mut mem) = setup_mode(mode);
        let mut card = FakeCard::new();
        s.dir.add(BASE, tiles * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, tiles);
        s.card_writes(BASE, tiles * TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        (s, os, ring, mem, card)
    }

    fn stage_in(mode: Mode, staging: u64, piece: u64) -> FakeStage {
        let mut stage = FakeStage::new(staging, piece);
        stage.compare = mode.compare;
        stage
    }

    /// Step 7: with the compare on, the readback step makes one set entry
    /// for the parts of its ranges on tiles with a ready slot (in flight
    /// like any entry, one block in one entry however many ranges touch it)
    /// and whole entries for the rest; a set that finds no staging room is
    /// carried, nothing forced.
    #[test]
    fn the_readback_step_compares_what_has_a_ready_slot_and_reads_the_rest_whole() {
        let (s, _os, _ring, _mem, _card) = card_tiles_in(Mode { scatter: true, compare: true }, 2);
        // A third tile that is not a card tile, in the same region.
        let s2 = &s;
        let ranges = [(BASE + 10, 20u64), (BASE + 40, 10), (BASE + TILE + 5, 100)];
        let mut stage = stage_in(Mode { scatter: true, compare: true }, 4 * TILE, TILE);
        let (mut out, mut taken) = (Vec::new(), Taken::default());
        // The harvest that carried the whole sends: nothing is ready, all whole.
        assert_eq!(read_back(s2, 1, &ranges, &mut stage, &mut out, &mut taken), Step::default());
        assert!(stage.sets.is_empty() && out.len() == 3, "three whole entries");
        for (i, _) in out.drain(..) {
            let (a, len) = stage.range(i);
            s.in_flight(a, len, false);
            stage.release(i);
        }
        // The next harvest: one set for all three ranges.
        let passes = crate::budget::total(crate::budget::Counter::FindPasses);
        assert_eq!(read_back(s2, 2, &ranges, &mut stage, &mut out, &mut taken), Step::default());
        // (At least: other tests compare too. Both tiles lie in one window: one dispatch.)
        assert!(crate::budget::total(crate::budget::Counter::FindPasses) > passes, "a compare's dispatches are counted as find passes");
        assert_eq!((out.len(), stage.sets.len(), stage.lists), (1, 1, 2));
        assert_eq!(out[0].1, HarvestEpoch(1));
        let set = &stage.sets[&out[0].0.0];
        assert_eq!(set.ranges, ranges.to_vec());
        assert_eq!((set.entries.len(), set.blocks), (2, 2), "block 0 of each tile, once, though two ranges touch the first");
        assert!(s.is_in_flight(BASE) && s.is_in_flight(BASE + TILE));
        // No staging room for the set's out buffer: carried whole, nothing forced.
        let mut stage = stage_in(Mode { scatter: true, compare: true }, 16, TILE);
        let (mut out, mut taken) = (Vec::new(), Taken::default());
        let step = read_back(s2, 3, &ranges, &mut stage, &mut out, &mut taken);
        assert_eq!(step, Step { carried: ranges.to_vec(), lost: vec![] });
        assert!(out.is_empty() && stage.live() == 0 && stage.sets.is_empty() && taken.entries.is_empty());
        assert!(!s.is_forced(BASE) && s.last_sent(BASE).is_some());
        // No entry left: carried too.
        let mut stage = stage_in(Mode { scatter: true, compare: true }, 4 * TILE, TILE);
        stage.no_entries = true;
        assert_eq!(read_back(s2, 3, &ranges, &mut stage, &mut out, &mut taken), Step { carried: ranges.to_vec(), lost: vec![] });
    }

    /// Step 7: more blocks changed than the out buffer takes. The landing
    /// lands what came back and carries the set's ranges; the next
    /// harvest's compare finds the rest (left different in the reference):
    /// none lost, none stored twice.
    #[test]
    fn an_overflow_is_carried_and_the_rest_found_by_the_next_compare() {
        let _alone = HAND_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let mode = Mode { scatter: true, compare: true };
        let (s, mut os, ring, mut mem, mut card) = card_tiles_in(mode, 2);
        // An out buffer of 256 blocks; the card changes one byte in each of 300.
        // (The cap rule has seen a find already, so the cap is the buffer's
        // 256, not the floor of a quiet spine: that case is the next test.)
        s.set_compare(64 * TILE, 256);
        s.compare_saw(200);
        let places: Vec<usize> = (0..300).map(|k| k * 256 + 7).collect();
        for &at in &places {
            card.mirror[at] = 0xC0 | (at % 13) as u8;
        }
        let range = (BASE, 2 * TILE);
        let back = card.read_back(&s, 2, range.0, range.1);
        let (set, out) = back.set.as_ref().expect("compared");
        assert_eq!((set.cap, set.blocks), (256, 512));
        // The title stores into a block the compare took and into one it left.
        os.write(BASE + 100, &[5; 2]);
        os.write(BASE + 299 * 256 + 100, &[6; 2]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        let l = land_set(&s, set, out, 1, |a, b, _| os.write(a, b));
        assert_eq!((l.found, l.stored, l.overflow), (300, 256, true), "256 blocks' bytes landed, the rest wait");
        assert_eq!((l.taken, l.left), (256, 44), "counted apart: taken, and left for a later compare");
        let handed = take_handed();
        assert!(union(&handed).contains(&range), "the set's ranges are carried");
        handed_back(handed, range);
        // Harvest 3 compares the range again: exactly the 44 left.
        let back = card.read_back(&s, 3, range.0, range.1);
        let (set, out) = back.set.as_ref().expect("compared");
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        let l = land_set(&s, set, out, 2, |a, b, _| os.write(a, b));
        assert_eq!((l.found, l.stored, l.overflow), (44, 44, false), "none lost, none twice");
        assert_eq!((l.taken, l.left), (44, 0));
        for &at in &places {
            let title = os.mem[&(BASE + at as u64 / TILE * TILE)][at % TILE as usize];
            assert_eq!(title, 0xC0 | (at % 13) as u8, "the card's byte at {at:#x} is in title memory");
        }
        assert_eq!((os.mem[&BASE][100], os.mem[&(BASE + TILE)][(299 * 256 + 100) % TILE as usize]), (5, 6), "the title's stores are kept");
        let p = s.harvest(4, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        assert!(nothing(&s.harvest(5, &mut os, &ring, &mut mem, || false)));
        for k in 0..2u64 {
            assert!(card.settled(&s, BASE + k * TILE));
            assert_eq!(card.mirror[(k * TILE) as usize..((k + 1) * TILE) as usize], os.mem[&(BASE + k * TILE)][..], "mirror and title memory agree");
        }
        // A buffer that cannot be read: nothing lands. The compare took the
        // blocks it reported into the reference, so comparing the ranges
        // again would find nothing there: they are not carried but resent
        // (no "last sent", no ready slot, whole from title memory).
        card.mirror[3 * 256 + 1] = 0x5A;
        let back = card.read_back(&s, 6, range.0, range.1);
        let (set, out) = back.set.as_ref().expect("compared");
        assert!(card.settled(&s, BASE), "the reference took the block the buffer should have named");
        let l = land_set(&s, set, &out[..8], 5, |_, _, _| panic!("stored from a broken buffer"));
        assert!(l.lost && !l.overflow && l.stored == 0);
        let handed = take_handed();
        assert!(!union(&handed).contains(&range), "not carried: a second compare would find nothing");
        handed_back(handed, range);
        for k in 0..2u64 {
            assert!(s.last_sent(BASE + k * TILE).is_none() && s.is_forced(BASE + k * TILE), "tile {k}: resent");
        }
        assert!(!card.read_back(&s, 6, range.0, range.1).compared(), "no slot is ready");
        let p = s.harvest(6, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.counts.card_first, 2, "both tiles go up whole from title memory");
        card.apply(&mem, &p);
        for k in 0..2u64 {
            assert!(card.settled(&s, BASE + k * TILE));
            assert_eq!(card.mirror[(k * TILE) as usize..((k + 1) * TILE) as usize], os.mem[&(BASE + k * TILE)][..], "mirror and title memory agree again");
        }
        assert!(card.read_back(&s, 7, range.0, range.1).compared(), "compared again from the harvest after the whole send");
    }

    /// Review of step 2: an out buffer that names a block outside its set.
    /// What it names soundly lands; the block the damaged record stood for
    /// is in the reference already and no later compare reports it, so the
    /// set's ranges are resent: the tiles lose "last sent" and their slots'
    /// readiness and go up whole from title memory (the lost result is
    /// overwritten in the mirror too: all three agree again).
    #[test]
    fn a_compare_buffer_that_cannot_be_trusted_is_resent_not_carried() {
        let _alone = HAND_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let mode = Mode { scatter: true, compare: true };
        let (s, mut os, ring, mut mem, mut card) = card_tiles_in(mode, 2);
        // (The fake title memory holds a tile from its first store on.)
        os.write(BASE + TILE + 9, &[0]);
        // The card changes a byte in blocks 1 and 5 of the first tile.
        card.mirror[256 + 3] = 0xA1;
        card.mirror[5 * 256 + 3] = 0xA2;
        let range = (BASE, 2 * TILE);
        let back = card.read_back(&s, 2, range.0, range.1);
        let (set, out) = back.set.as_ref().expect("compared");
        assert!(card.settled(&s, BASE), "the reference took both blocks");
        // The second record's entry id is damaged.
        let mut out = out.clone();
        out[(compare::HEADER + compare::ID_BYTES) as usize] = 0xEE;
        let l = land_set(&s, set, &out, 1, |a, b, _| os.write(a, b));
        assert!(l.lost, "not to be trusted");
        assert_eq!((l.found, l.taken, l.stored), (2, 1, 1), "the sound record landed");
        let handed = take_handed();
        assert!(!union(&handed).contains(&range), "not carried");
        handed_back(handed, range);
        for k in 0..2u64 {
            assert!(s.last_sent(BASE + k * TILE).is_none() && s.is_forced(BASE + k * TILE), "tile {k}: resent");
        }
        assert!(!card.read_back(&s, 2, range.0, range.1).compared(), "no slot is ready");
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.counts.card_first, 2);
        card.apply(&mem, &p);
        assert_eq!((os.mem[&BASE][256 + 3], os.mem[&BASE][5 * 256 + 3]), (0xA1, 0), "the landed result is kept, the lost one is lost");
        for k in 0..2u64 {
            assert!(card.settled(&s, BASE + k * TILE));
            assert_eq!(card.mirror[(k * TILE) as usize..((k + 1) * TILE) as usize], os.mem[&(BASE + k * TILE)][..], "mirror and title memory agree again");
        }
        assert!(card.read_back(&s, 3, range.0, range.1).compared(), "compared again from the harvest after the whole send");
    }

    /// The cap after an overflow: the carried set's compare takes everything
    /// left in one go. A quiet spine (the cap at its floor of 64 blocks)
    /// meets a burst of 300 changed blocks: 64 land, the card reported 300,
    /// the ranges are carried. The next set's cap is at least 300, so its
    /// compare takes the 236 left, and a block the card changed since, with
    /// no second overflow and nothing carried.
    #[test]
    fn a_carried_overflow_is_taken_whole_by_the_next_compare() {
        let _alone = HAND_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let mode = Mode { scatter: true, compare: true };
        let (s, mut os, ring, mut mem, mut card) = card_tiles_in(mode, 2);
        let places: Vec<usize> = (0..300).map(|k| k * 256 + 7).collect();
        for &at in &places {
            card.mirror[at] = 0xC0 | (at % 13) as u8;
        }
        let range = (BASE, 2 * TILE);
        let back = card.read_back(&s, 2, range.0, range.1);
        let (set, out) = back.set.as_ref().expect("compared");
        assert_eq!((set.cap, set.blocks), (compare::CAP_MIN, 512), "a quiet spine: the floor");
        assert_eq!(out.len() as u64, compare::out_bytes(64), "and a small copy to staging");
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        let l = land_set(&s, set, out, 1, |a, b, _| os.write(a, b));
        assert_eq!((l.found, l.taken, l.left, l.stored, l.overflow), (300, 64, 236, 64, true));
        let handed = take_handed();
        assert!(union(&handed).contains(&range), "the set's ranges are carried");
        handed_back(handed, range);
        // The card changes one more block meanwhile.
        card.mirror[400 * 256 + 9] = 0x77;
        let back = card.read_back(&s, 3, range.0, range.1);
        let (set, out) = back.set.as_ref().expect("compared");
        assert!(set.cap >= 300, "at least the count the card reported: {}", set.cap);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        let l = land_set(&s, set, out, 2, |a, b, _| os.write(a, b));
        assert_eq!((l.found, l.taken, l.left, l.stored, l.overflow), (237, 237, 0, 237, false), "everything left, in one go");
        let handed = take_handed();
        assert!(!union(&handed).contains(&range), "nothing carried again");
        handed_back(handed, range);
        for &at in places.iter().chain(&[400 * 256 + 9]) {
            assert_eq!(os.mem[&(BASE + at as u64 / TILE * TILE)][at % TILE as usize], card.mirror[at], "the card's byte at {at:#x} is in title memory");
        }
        for k in 0..2u64 {
            assert!(card.settled(&s, BASE + k * TILE));
        }
    }

    /// 2.8b review 2: a carried range was read back only if the title
    /// submitted again. Now the line asks a harvest for carried ranges when
    /// nothing else is coming, once per landing that came while they were
    /// carried: not before a landing (a harvest then would find the same
    /// full staging and carry again, for ever), and not again until the
    /// next one.
    #[test]
    fn carried_ranges_want_a_harvest_once_per_landing() {
        let _alone = HAND_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let mine = (0x7_1100_0000u64, 64u64);
        let others = take_handed();
        assert!(!carried_wants_harvest(), "nothing carried");
        entries_landed();
        assert!(!carried_wants_harvest(), "a landing with nothing carried asks nothing");
        // A harvest carries a range (no staging room).
        carry(vec![mine]);
        assert!(!carried_wants_harvest(), "no landing yet: a harvest now would only carry it again");
        // A batch's harvest entries land: room is back.
        entries_landed();
        assert!(carried_wants_harvest(), "the line asks a harvest");
        assert!(!carried_wants_harvest(), "once");
        // That harvest takes the range and carries it again: nothing is
        // asked until the next landing.
        assert!(union(&take_handed()).contains(&mine));
        carry(vec![mine]);
        assert!(!carried_wants_harvest());
        entries_landed();
        // A submission's own harvest takes it first: nothing left to ask for.
        assert!(union(&take_handed()).contains(&mine));
        assert!(!carried_wants_harvest(), "taken by a harvest that came anyway");
        // An overflow carried by the landing itself (`land_set`), then the
        // landing's end: asked.
        carry(vec![mine]);
        entries_landed();
        assert!(carried_wants_harvest());
        handed_back(take_handed(), mine);
        handed(others);
    }

    /// Gives back to the hand-over what a test took that is not its own.
    fn handed_back(taken: Vec<Arc<Vec<(u64, u64)>>>, mine: (u64, u64)) {
        handed(taken.into_iter().filter(|r| !r.contains(&mine)));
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
    /// scatter records; read back whole, then found by the compare): the
    /// batch's range finds no room at harvest 2 and is read by harvest 3.
    /// Title stores made meanwhile are kept, whichever harvest sent them;
    /// only the card's bytes land; a later store of the old value still goes
    /// up.
    #[test]
    fn the_landing_of_a_carried_range_keeps_title_stores_made_meanwhile() {
        all_modes(|mode| {
            let scatter = mode.scatter;
            let (s, mut os, ring, mut mem, mut card) = card_tiles_in(mode, 1);
            let mut stage = stage_in(mode, 2 * TILE, TILE);
            let range = (BASE, TILE);
            // Batch A (sent after harvest 1) writes 8..12 on the card.
            card.mirror[8..12].copy_from_slice(&[9; 4]);
            // Harvest 2: no room for A's range. The title stores 100..104,
            // and harvest 2 sends it.
            carried_once(&s, &mut stage, 2, range);
            os.write(BASE + 100, &[7; 4]);
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            assert_eq!(p.copies.len() as u64 + p.records(), 1, "exactly the title's run, scatter {scatter}");
            card.apply(&mem, &p);
            assert_eq!((&card.mirror[8..12], &card.mirror[100..104]), (&[9u8; 4][..], &[7u8; 4][..]), "the card's bytes wait in the mirror");
            // Harvest 3 reads the range back (after harvest 2's sync, before its own).
            let (mut out, mut taken) = (Vec::new(), Taken::default());
            assert_eq!(read_back(&s, 3, &[range], &mut stage, &mut out, &mut taken), Step::default());
            let through = out[0].1;
            assert_eq!(through, HarvestEpoch(2));
            assert_eq!(stage.sets.len(), usize::from(mode.compare), "{mode:?}");
            let back = card.read_back(&s, 3, BASE, TILE);
            assert_eq!(back.compared(), mode.compare);
            // The title stores 200..204 after that copy; harvest 3 sends it
            // before the landing.
            os.write(BASE + 200, &[5; 4]);
            let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            // The landing: only the card's bytes.
            let stored = back.land(&s, through.0, &mut os);
            assert_eq!(stored, 4, "only the card's bytes, {mode:?}");
            let title = os.mem[&BASE].clone();
            assert_eq!(title[8..12], [9; 4], "the card's bytes landed");
            assert_eq!(title[100..104], [7; 4], "the store sent while the range was carried is kept");
            assert_eq!(title[200..204], [5; 4], "the store sent after the readback is kept");
            assert!(nothing(&s.harvest(4, &mut os, &ring, &mut mem, || false)), "last sent agrees with the mirror");
            assert_eq!(card.mirror[..TILE as usize], title[..], "mirror and title memory agree, every byte");
            // And a later same-value store still goes up.
            os.write(BASE + 8, &[0; 4]);
            let p = s.harvest(5, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            assert_eq!(card.mirror[8..12], [0; 4]);
            assert!(!mode.compare || card.settled(&s, BASE));
        });
    }

    /// A byte the card wrote and the title stored while its range was
    /// carried: the title's store went up over it (harvest 2), the readback
    /// (harvest 3) sees the title's byte, and it is the title's everywhere.
    #[test]
    fn a_byte_both_wrote_while_its_range_was_carried_ends_as_the_titles() {
        all_modes(|mode| {
            let (s, mut os, ring, mut mem, mut card) = card_tiles_in(mode, 1);
            let mut stage = stage_in(mode, 2 * TILE, TILE);
            let range = (BASE, TILE);
            card.mirror[20] = 9;
            card.mirror[40] = 4;
            carried_once(&s, &mut stage, 2, range);
            os.write(BASE + 20, &[7]);
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            let (mut out, mut taken) = (Vec::new(), Taken::default());
            read_back(&s, 3, &[range], &mut stage, &mut out, &mut taken);
            let back = card.read_back(&s, 3, BASE, TILE);
            let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            assert_eq!(back.land(&s, out[0].1.0, &mut os), 1, "the card's other byte alone, {mode:?}");
            assert_eq!((os.mem[&BASE][20], card.mirror[20]), (7, 7), "title and mirror agree on the title's");
            assert_eq!((os.mem[&BASE][40], card.mirror[40]), (4, 4), "the card's other byte landed");
            assert!(nothing(&s.harvest(4, &mut os, &ring, &mut mem, || false)));
            assert!(!mode.compare || card.settled(&s, BASE));
        });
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

/// C10: the results tracker on its own.
#[cfg(test)]
mod results_tests {
    use super::{Hand, Results};
    use std::sync::Arc;

    /// The hand-over's own bookkeeping: a batch's sets share a ticket; a take
    /// holds every ticket it took; a carry holds the lowest open one.
    #[test]
    fn the_hand_over_gives_tickets_to_batches_and_takes() {
        let mut h = Hand::new();
        h.hand_over([Arc::new(vec![(0x1000, 8)]), Arc::new(Vec::new()), Arc::new(vec![(0x3000, 4)])]);
        h.hand_over([Arc::new(Vec::new())]);
        assert_eq!(h.results().issued(), 1, "one batch that wrote: one ticket; nothing written: none");
        h.hand_over([Arc::new(vec![(0x5000, 4)])]);
        let taken = h.take(3);
        assert_eq!(taken.len(), 3);
        assert_eq!(h.results().upto(), 0, "both batches open in the take");
        // Harvest 3 carries one range; its landing lets go of its take.
        h.carry(vec![(0x5000, 4)]);
        h.results().landed(3);
        assert_eq!(h.results().upto(), 0, "the carry holds the lowest open ticket (1)");
        h.hand_over([Arc::new(vec![(0x7000, 4)])]);
        assert_eq!(h.take(4).len(), 2, "the carried set and batch 3's");
        h.results().landed(4);
        assert_eq!(h.results().upto(), 3);
        assert!(h.take(5).is_empty());
    }

    #[test]
    fn a_ticket_closes_once_the_take_that_holds_it_lands() {
        let mut r = Results::new();
        assert_eq!((r.issued(), r.upto()), (0, 0));
        let (a, b) = (r.handed(1), r.handed(1));
        assert_eq!((a, b, r.upto()), (1, 2, 0), "both open");
        r.taken(5, [a, b]);
        assert_eq!(r.upto(), 0, "taken is not landed");
        r.landed(4);
        assert_eq!(r.upto(), 0, "an earlier harvest's landing lets go of nothing of 5");
        let c = r.handed(1);
        r.landed(5);
        assert_eq!(r.upto(), 2, "1 and 2 landed; 3 is still in the hand-over");
        r.taken(6, [c]);
        r.landed(9);
        assert_eq!(r.upto(), 3);
    }

    #[test]
    fn a_carried_range_keeps_the_lowest_open_ticket_until_a_later_take_lands() {
        let mut r = Results::new();
        let (a, b) = (r.handed(1), r.handed(1));
        r.taken(1, [a, b]);
        // Harvest 1 could not read one range back: carried, under ticket 1.
        assert_eq!(r.carried(), a);
        r.landed(1);
        assert_eq!(r.upto(), 0, "the carry holds ticket 1, so 2 counts as not landed either");
        let c = r.handed(1);
        // Harvest 2 takes the carried set (ticket 1) and batch 3's.
        r.taken(2, [a, c]);
        r.landed(2);
        assert_eq!(r.upto(), 3);
    }

    #[test]
    fn a_compare_that_overflows_at_its_landing_carries_before_its_take_lets_go() {
        let mut r = Results::new();
        let a = r.handed(1);
        r.taken(1, [a]);
        let b = r.handed(1);
        // The landing of harvest 1's entries carries (overflow), then `Harvested(1)`.
        assert_eq!(r.carried(), a);
        r.landed(1);
        assert_eq!(r.upto(), 0);
        r.taken(2, [a, b]);
        r.landed(2);
        assert_eq!(r.upto(), 2);
    }

    #[test]
    fn a_harvest_with_no_entry_lets_go_of_its_take_alone() {
        let mut r = Results::new();
        let (a, b) = (r.handed(1), r.handed(1));
        r.taken(1, [a]);
        r.taken(2, [b]);
        // Harvest 2 made no entry (sealed, given up): resolved at once; 1 is still out.
        r.resolved(2);
        assert_eq!(r.upto(), 0, "ticket 1 is still out");
        r.landed(1);
        assert_eq!(r.upto(), 2);
        r.resolved(7);
        assert_eq!(r.upto(), 2, "a harvest that took nothing changes nothing");
    }
}
