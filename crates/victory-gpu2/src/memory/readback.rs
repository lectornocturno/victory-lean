//! The readback list: the only card results copied into title memory.
//!
//! **Every range the card writes is on it** ([`written`], PM decision after
//! digest section 17): without its card results in title memory, "last
//! sent" cannot see a title store of the value a tile held before the card
//! changed it. The landing stores only the bytes the card changed against
//! "last sent" (`Spine::land_as`); a written entry never stores whole.
//!
//! Session 2.2's read trap (and 2.4's view trap) say what the title's CPU
//! reads of the card's writes:
//! - bottom-of-pipe values (frame tokens): the landing stores them with the
//!   CPU (`line::Landing::Value`); nothing to copy;
//! - a few shader-result buffers (the city's three 128 KiB ones, the water
//!   maps): **fixed entries**, named when the buffer is made
//!   ([`buffer`], by 2.5 at creation, never by address), copied mirror →
//!   staging at the end of a batch that writes them and stored by the landing;
//! - the destinations of title copies that land in memory no mirrored
//!   buffer covers: **copy entries**, made per copy at translation
//!   (`Card::record_copy`) and finished by the landing (from staging, or a CPU
//!   copy when the source is not mirrored either, as the old core did).
//!
//! - every other range the card writes (UAVs, copy destinations, storing root
//!   views): **written entries**. Translation records no readback for them:
//!   a piece keeps the ranges it writes, the line hands them over when the
//!   piece is sent, and the **next harvest's readback step** makes the
//!   entries and records one readback list for all of them
//!   (`narrow::read_back`, `Card::record_readbacks`): one entry a range,
//!   copied mirror → staging whole, or, with the card-side compare on
//!   (`VICTORY_COMPARE`), one entry for the harvest's **compare set**
//!   ([`written_set`]), whose staging is the compare's out buffer (the
//!   256-byte blocks the card found changed) and whose landing lands those
//!   blocks. A range that finds no staging room, no entry or no list is
//!   **carried** to the next harvest; nothing is sent whole for it. An entry
//!   lands once, at the landing of the batch that took its harvest, and is
//!   released there (`memory::readback_done`).
//! - a title copy with both sides mirrored (`Card::record_copy`, the card
//!   route) still makes a written entry of its own at translation and
//!   records its readback in the list, right after the copy; with no staging
//!   room it goes without one, and its destination comes back as a written
//!   range like the others.
//!
//! Every byte read back here counts `ReadbackBytes`; nothing else in the core
//! copies card results back (`budget::Counter::CopybackBytes` stays 0).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{Readback, ReadbackIndex, ReadbackKind};

/// Fixed entries there can be; copy entries take the indices above.
const FIXED: u16 = 256;

/// Where a copy entry's bytes come from at the landing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum From {
    /// Readback staging (the card copied the source there).
    Staging(u64),
    /// Title memory (neither side mirrored: a CPU copy, as the old core did).
    Title(u64),
    /// Merge mode (`harvest::merge`): a find's piece of its out buffer in PC memory (the card's shader
    /// stored the found pairs there).
    Found(u64),
}

#[derive(Clone)]
struct Entry {
    rb: Readback,
    from: Option<From>,
    /// A harvest's compare set, when the entry is one ([`written_set`]). It
    /// lives and dies with the entry, under the table's lock: kept in a map
    /// of its own beside the table (as first built), a release that had
    /// freed the slot could then remove the set of a new entry made in that
    /// slot in between (review of step 2).
    set: Option<std::sync::Arc<super::compare::Set>>,
    /// C5: a water texture's read back ([`texture_entry`]): its staging holds
    /// the texture's footprints, and its landing tiles them into title memory.
    #[cfg(windows)]
    tex: Option<std::sync::Arc<crate::texback::Target>>,
}

struct Table {
    fixed: Vec<Entry>,
    copies: Vec<Option<Entry>>,
    next: usize,
}

static TABLE: Mutex<Table> = Mutex::new(Table { fixed: Vec::new(), copies: Vec::new(), next: 0 });
/// Bytes read back by landings (whole entry lengths), since the start (the
/// log line).
pub(crate) static BYTES: AtomicU64 = AtomicU64::new(0);
/// Of them, bytes the landings stored into title memory (2.8b).
pub(crate) static STORED: AtomicU64 = AtomicU64::new(0);

/// A written entry for a harvest's compare set (`narrow::read_back`): its
/// staging is the compare's out buffer (`compare::out_bytes` of its cap),
/// copied by the harvest's readback list; its landing ([`land`]) lands the
/// blocks the card found. None when every entry is taken.
pub(crate) fn written_set(set: super::compare::Set) -> Option<ReadbackIndex> {
    let len = set.out_len();
    let address = set.ranges.first().map_or(0, |r| r.0);
    put_copy(&mut table(), Entry { rb: Readback { address, len, kind: ReadbackKind::Written }, from: None, set: Some(std::sync::Arc::new(set)), #[cfg(windows)] tex: None })
}

/// The compare set of entry `index`, if it is one.
pub(crate) fn set_of(index: ReadbackIndex) -> Option<std::sync::Arc<super::compare::Set>> {
    if index.0 < FIXED {
        return None;
    }
    table().copies.get((index.0 - FIXED) as usize)?.as_ref()?.set.clone()
}

/// The title ranges entry `index` reads back: its own, or its compare
/// set's.
pub(crate) fn ranges(index: ReadbackIndex) -> Vec<(u64, u64)> {
    match set_of(index) {
        Some(set) => set.ranges.clone(),
        None => entry(index).map(|e| (e.address, e.len)).into_iter().collect(),
    }
}

/// Whether the list's lock is taken right now (a look by the watch).
pub(crate) fn busy() -> bool {
    super::held::busy(&TABLE)
}

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A shader-result buffer the title's CPU reads, named when it is made: its
/// fixed entry. None if the fixed list is full (logged). shortcut: nothing
/// names them yet; 2.5 does at creation (the city's three 128 KiB buffers:
/// digest section 10; how to know them at creation is 2.5's to find).
pub fn buffer(address: u64, len: u64) -> Option<ReadbackIndex> {
    let mut t = table();
    if let Some(i) = t.fixed.iter().position(|e| e.rb.address == address && e.rb.len == len) {
        return Some(ReadbackIndex(i as u16));
    }
    if t.fixed.len() >= FIXED as usize {
        tracing::warn!(len, "readback list: fixed entries used up");
        return None;
    }
    t.fixed.push(Entry { rb: Readback { address, len, kind: ReadbackKind::Buffer }, from: None, set: None, #[cfg(windows)] tex: None });
    Some(ReadbackIndex(t.fixed.len() as u16 - 1))
}

/// The fixed entries.
pub(crate) fn fixed() -> Vec<Readback> {
    table().fixed.iter().map(|e| e.rb).collect()
}

/// A written entry for `[address, address + len)`, a range the card writes
/// (said with [`super::card_writes`], for which [`super::must_read_back`]
/// is true). The range must lie in one region (split it where
/// [`super::locate`] would). Two makers:
/// - the harvest's readback step (`narrow::read_back`), one a range handed
///   over since the last harvest: its copy is recorded by that harvest's
///   readback list (`Card::record_readbacks`), it lands with the harvest's
///   own `through` at the landing of the batch that takes the harvest
///   ([`land`]), and is released there;
/// - a card-route title copy (`Card::record_copy`), at translation: its copy
///   is recorded in the list right after the title's (`Card::record_readback`),
///   it lands with the batch and is [`release`]d with the translation (a list
///   submitted again copies to the same staging place).
///
/// Its staging is made at its first record and lives with the entry.
///
/// None when every copy and written entry is taken (logged once): the
/// harvest carries the range to its next readback step, and a card-route
/// copy goes without an entry of its own. Nothing is sent whole for it.
pub fn written(address: u64, len: u64) -> Option<ReadbackIndex> {
    let mut t = table();
    put_copy(&mut t, Entry { rb: Readback { address, len, kind: ReadbackKind::Written }, from: None, set: None, #[cfg(windows)] tex: None })
}

/// An entry's staging (fixed or written), made at its first card copy
/// (`alloc`) and kept.
pub(crate) fn staging_of(index: ReadbackIndex, alloc: impl FnOnce() -> Option<u64>) -> Option<u64> {
    let mut t = table();
    let e = if index.0 < FIXED {
        t.fixed.get_mut(index.0 as usize)?
    } else {
        t.copies.get_mut((index.0 - FIXED) as usize)?.as_mut()?
    };
    if let Some(From::Staging(at)) = e.from {
        return Some(at);
    }
    let at = alloc()?;
    e.from = Some(From::Staging(at));
    Some(at)
}

/// Merge mode: the piece of the find's out buffer of a find's entry, made at its record (`alloc`) and kept
/// until the entry is released.
pub(crate) fn found_of(index: ReadbackIndex, alloc: impl FnOnce() -> Option<u64>) -> Option<u64> {
    let mut t = table();
    let e = t.copies.get_mut(index.0.checked_sub(FIXED)? as usize)?.as_mut()?;
    if let Some(From::Found(at)) = e.from {
        return Some(at);
    }
    let at = alloc()?;
    e.from = Some(From::Found(at));
    Some(at)
}

/// A copy entry for a title copy's destination `[dst, dst + len)`. It lives
/// as long as the translation that made it ([`release`]): a list submitted
/// again lands it again, from the same staging.
pub(crate) fn copy_entry(dst: u64, len: u64, from: From) -> Option<ReadbackIndex> {
    let mut t = table();
    put_copy(&mut t, Entry { rb: Readback { address: dst, len, kind: ReadbackKind::CopyDest }, from: Some(from), set: None, #[cfg(windows)] tex: None })
}

/// C5: a copy entry for a water texture's read back: `staging` bytes at `at`
/// of readback staging hold the target's footprints (copied by the piece's
/// list), landed by tiling them into the texture's title memory
/// (`texback::land`). It lives as long as the translation that made it.
#[cfg(windows)]
pub(crate) fn texture_entry(target: std::sync::Arc<crate::texback::Target>, at: u64, staging: u64) -> Option<ReadbackIndex> {
    let mut t = table();
    let address = target.address;
    put_copy(&mut t, Entry { rb: Readback { address, len: staging, kind: ReadbackKind::CopyDest }, from: Some(From::Staging(at)), set: None, tex: Some(target) })
}

/// A free slot above the fixed entries for `e`; None if every one is live
/// (a live entry is never overwritten: its translation would free the newer
/// entry's staging while that is in flight).
fn put_copy(t: &mut Table, e: Entry) -> Option<ReadbackIndex> {
    let slots = (u16::MAX - FIXED) as usize;
    if t.copies.len() < slots {
        t.copies.resize(slots, None);
    }
    let mut i = t.next;
    for _ in 0..slots {
        if t.copies[i].is_none() {
            break;
        }
        i = (i + 1) % slots;
    }
    if t.copies[i].is_some() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::error!(
                "readback list: copy and written entries used up (translations not released, or harvests' entries not landed): written ranges are carried to the next harvest, a card-route copy goes without a readback of its own, a copy into unmirrored memory is refused"
            )
        });
        return None;
    }
    t.copies[i] = Some(e);
    t.next = (i + 1) % slots;
    Some(ReadbackIndex(FIXED + i as u16))
}

/// Copy or written entry `index` is done with: the translation that made it
/// is gone (its list was reset or freed), or it is a harvest's entry and has
/// landed, was carried, or its harvest was abandoned. The entry and its
/// staging go.
pub fn release(index: ReadbackIndex) {
    if index.0 < FIXED {
        return;
    }
    // (The entry and its compare set, if it is one, go together.)
    let e = table().copies.get_mut((index.0 - FIXED) as usize).and_then(Option::take);
    #[cfg(windows)]
    if let Some(Entry { rb, from: Some(From::Found(at)), .. }) = e
        && let Some(c) = super::card::card()
    {
        c.found_free(at, rb.len);
        return;
    }
    if let Some(Entry { rb, from: Some(From::Staging(at)), .. }) = e
        && let Some(c) = super::card::card()
    {
        c.readback.lock().unwrap_or_else(|e| e.into_inner()).free(at, rb.len);
    }
}

/// Entry `index`.
pub(crate) fn entry(index: ReadbackIndex) -> Option<Readback> {
    let t = table();
    if index.0 < FIXED {
        t.fixed.get(index.0 as usize).map(|e| e.rb)
    } else {
        t.copies.get((index.0 - FIXED) as usize).and_then(|e| e.as_ref()).map(|e| e.rb)
    }
}

/// The landing of entry `index` (after its batch's host fence, in the order
/// of the batches, after [`super::landed`]): what the card changed is stored
/// into title memory. `after` is the [`super::Harvest::through`] of the
/// batch's own take.
///
/// A compare set's entry lands the blocks its out buffer names
/// (`narrow::land_set`); any other entry its whole staging, of which only
/// what differs from "last sent" is stored.
///
/// Limit, for the entries translations make (copy entries, a card-route
/// copy's written entry; a harvest's entries are each one harvest's and one
/// landing's): one staging place per entry, so two submissions of the same
/// list in flight at once share it; the host queue runs them in order, but
/// the first one's landing may read after the second one's copy (ledger:
/// rule 4b, counted `shared-staging`).
/// The compare landing's stores into title memory (`trace` notes them).
struct TitleStore {
    through: u64,
}

/// C10 (`VICTORY_CLOBBER_COUNT=1`): counts the bytes of title memory at
/// `at` that differ from `then` ("last sent" as of the landing's `through`)
/// right before a landing stores there: title stores no harvest has read,
/// which the landing overwrites with an older card result (or a race the
/// title made with the card). Counted only where title memory could be read.
fn count_over(at: u64, then: &[u8]) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("VICTORY_CLOBBER_COUNT").is_ok_and(|v| v.trim() == "1")) {
        return;
    }
    let mut buf = [0u8; 256];
    let mut n = 0u64;
    for (k, want) in then.chunks(buf.len()).enumerate() {
        let got = &mut buf[..want.len()];
        // (No fetch: the landing holds the card lock. A tile it stores into is not sealed.)
        if !super::safe::read(at as usize + k * 256, got) {
            continue;
        }
        n += got.iter().zip(want).filter(|(a, b)| a != b).count() as u64;
    }
    if n != 0 {
        crate::budget::add(crate::budget::Counter::LandClobberBytes, n);
        static TOLD: AtomicU64 = AtomicU64::new(0);
        if TOLD.fetch_add(1, Ordering::Relaxed) < 20 {
            tracing::warn!(target: "memory", at = format_args!("{at:#x}"), bytes = n, "landing: stores a card result over a title store no harvest has read (C10 counter)");
        }
    }
}

/// A written entry's stores (`trace` notes them).
struct TracedStore {
    traced: super::trace::Kind,
    after: u64,
}

impl super::harvest::Store for TracedStore {
    fn run(&mut self, a: u64, b: &[u8], whole: bool) {
        // (Diagnostics: the last stores of landings, `trace`.)
        super::trace::note(a, b.len() as u64, self.traced, whole, self.after);
        super::write_title(a, b);
    }

    fn over(&mut self, at: u64, then: &[u8]) {
        count_over(at, then);
    }
}

impl super::harvest::Store for TitleStore {
    fn over(&mut self, at: u64, then: &[u8]) {
        count_over(at, then);
    }

    fn run(&mut self, at: u64, bytes: &[u8], whole: bool) {
        // (Diagnostics: the last stores of landings, `trace`.)
        super::trace::note(at, bytes.len() as u64, super::trace::Kind::Written, whole, self.through);
        super::write_title(at, bytes);
    }

    fn runs(&mut self, base: u64, block: &[u8], runs: &[super::harvest::Run]) {
        // One note for the runs' span (a fault's diagnosis looks for an address in a note's range).
        if let (Some(first), Some(last)) = (runs.first(), runs.last()) {
            let (a, b) = (u64::from(first.off), u64::from(last.off + last.len));
            super::trace::note(base + a, b - a, super::trace::Kind::Written, false, self.through);
        }
        super::write_title_runs(base, block, runs);
    }

    fn read(&mut self, at: u64, dst: &mut [u8]) -> bool {
        // (Merge mode's landing: what the title holds now. No fetch: the landing holds the tile's shard,
        // and a tile it lands on is not sealed. Memory that cannot be read fails the read.)
        super::safe::read(at as usize, dst)
    }
}

pub fn land(index: ReadbackIndex, after: super::HarvestEpoch) {
    let e = {
        let t = table();
        if index.0 < FIXED {
            t.fixed.get(index.0 as usize).cloned()
        } else {
            t.copies.get((index.0 - FIXED) as usize).cloned().flatten()
        }
    };
    let Some(e) = e else { return };
    // (2.8h: the landing thread's wall here, and the items.)
    let _t = crate::budget::timed(crate::budget::Counter::LandNs);
    crate::budget::add(crate::budget::Counter::LandItems, 1);
    let (dst, len) = (e.rb.address, e.rb.len);
    if let Some(set) = e.set.clone() {
        // A harvest's compare: the blocks the card found, landed whole. (Merge mode: a find's pairs,
        // read where the card's shader stored them.)
        let Some(c) = super::card::card() else { return };
        let out = match e.from {
            Some(From::Staging(at)) => c.staging(at, len),
            #[cfg(windows)]
            Some(From::Found(at)) => c.found(at, len),
            _ => return,
        };
        let l = super::narrow::land_set_with(super::spine(), &set, out, after.0, TitleStore { through: after.0 });
        // (Merge mode: nothing was copied to staging; what crossed the bus is the pairs the find stored,
        // their ids and the counter.)
        let len = if set.pairs { super::compare::HEADER + l.taken * (super::compare::ID_BYTES + super::compare::PAIR) } else { len };
        if set.pairs {
            crate::budget::add(crate::budget::Counter::FoundPairBytes, l.taken * super::compare::PAIR);
        }
        if l.no_sent + l.whole_undo != 0 {
            use super::instr::{N, add};
            add(N::RbWholeSkippedBytes, l.no_sent + l.whole_undo);
            add(N::RbWholeSkippedNoSentBytes, l.no_sent);
            add(N::RbWholeSkippedWholeUndoBytes, l.whole_undo);
        }
        super::instr::landed_entry(len, l.stored);
        BYTES.fetch_add(len, Ordering::Relaxed);
        STORED.fetch_add(l.stored, Ordering::Relaxed);
        super::instr::add(super::instr::N::RbStoredBytes, l.stored);
        use crate::budget::{Counter, add};
        add(Counter::ReadbackBytes, len);
        add(Counter::ReadbackStoredBytes, l.stored);
        // (Taken blocks only: one left for a later compare is counted when
        // that one takes it, and until then as overflowed, every time.)
        add(Counter::CompareBlocksFound, l.taken);
        add(Counter::CompareBlocksOverflowed, l.left);
        add(Counter::CompareOverflows, u64::from(l.overflow));
        return;
    }
    #[cfg(windows)]
    if let Some(target) = e.tex.clone() {
        let (Some(From::Staging(at)), Some(c)) = (e.from, super::card::card()) else { return };
        let stored = crate::texback::land(&target, c.staging(at, len));
        super::instr::landed_entry(len, stored);
        BYTES.fetch_add(len, Ordering::Relaxed);
        STORED.fetch_add(stored, Ordering::Relaxed);
        crate::budget::add(crate::budget::Counter::ReadbackBytes, len);
        crate::budget::add(crate::budget::Counter::ReadbackStoredBytes, stored);
        return;
    }
    let stored = match e.from {
        Some(From::Staging(at)) => {
            let Some(c) = super::card::card() else { return };
            let bytes = c.staging(at, len);
            // Only what the card changed against "last sent" is stored, and
            // "last sent" takes it (the mirror already holds these bytes).
            // A written entry never stores whole: where "last sent" cannot
            // tell the card's bytes, nothing is stored and the bytes are
            // counted (`Spine::land_as`).
            let kind = match e.rb.kind {
                ReadbackKind::CopyDest => super::harvest::Landed::CopyDest,
                _ => super::harvest::Landed::Written,
            };
            let traced = if kind == super::harvest::Landed::CopyDest { super::trace::Kind::CopyDest } else { super::trace::Kind::Written };
            let l = super::spine().land_traced_with(kind, dst, bytes, after.0, TracedStore { traced, after: after.0 });
            if l.no_sent + l.whole_undo != 0 {
                use super::instr::{N, add};
                add(N::RbWholeSkippedBytes, l.no_sent + l.whole_undo);
                add(N::RbWholeSkippedNoSentBytes, l.no_sent);
                add(N::RbWholeSkippedWholeUndoBytes, l.whole_undo);
            }
            l.stored
        }
        Some(From::Found(_)) => return,
        Some(From::Title(src)) => {
            // (A sealed destination is fetched by the source's read below
            // only if they overlap: fetch it too, so the store is not refused.)
            super::fetch_sealed(dst, len);
            let mut buf = vec![0u8; len as usize];
            super::read_title(src, &mut buf);
            super::trace::note(dst, len, super::trace::Kind::CopyCpu, true, after.0);
            super::write_title(dst, &buf);
            len
        }
        None => return,
    };
    super::instr::landed_entry(len, stored);
    BYTES.fetch_add(len, Ordering::Relaxed);
    STORED.fetch_add(stored, Ordering::Relaxed);
    super::instr::add(super::instr::N::RbStoredBytes, stored);
    crate::budget::add(crate::budget::Counter::ReadbackBytes, len);
    crate::budget::add(crate::budget::Counter::ReadbackStoredBytes, stored);
}
