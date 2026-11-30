//! The harvest: what the title wrote since the last one, read into the
//! upload ring as copies for the sync list. Platform-free (the kernel's
//! write watching, protection and reads come through [`Os`]), so it is
//! tested natively; `super::win` gives the real one.
//!
//! One harvest, in order:
//! 1. Write-watched regions: the kernel's dirty 4 KiB pages of their
//!    **bound** tiles, asked and reset in one call per bound run.
//! 2. View memory: dirty physical pages are guarded again, then handed out
//!    with every bound address that shows them (`super::physical`).
//! 3. Tiles forced dirty (bound just now, remapped, written by the kernel or
//!    a DMA, our own landings): whole.
//!
//! Steps 1-3 also look at **tracked** tiles ([`Spine::track`]: texture
//! memory, whose card copy is a host texture, not the mirror): their dirty
//! tiles are handed to the subscribers in [`Plan::runs`] and never copied.
//! 4. Each tile's dirty 4 KiB parts are read into the ring as copies to its
//!    mirror place. A tile the card writes ([`Spine::card_writes`]) keeps the
//!    bytes last sent to the mirror ("last sent"): only the byte runs that
//!    differ from them go up, so the title's writes to one part of a page do
//!    not undo what the card wrote to another (the mixed page).
//!
//! "Last sent" is only exact if it follows the card's writes too: every
//! range the card writes is read back after its batch, and the landing
//! ([`Spine::land`]) stores the bytes the card changed into title memory and
//! into "last sent" together. A title store of the value the tile held before
//! the card changed it (a counter reset, a memset) then differs from "last
//! sent" and goes up (digest section 17).
//!
//! Every reset and guard comes before the read, so a write during the harvest
//! is seen by the next one. Copies to one tile never overlap within a
//! harvest, so the sync list can run them in any order.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, RwLock};

use super::directory::{Directory, RegionKind};
use super::instr::{self, By, Src};
use super::physical::{Physical, Protect};
use super::{PAGE, PageRun, TILE};

/// 4 KiB parts of a tile.
const PARTS: u64 = TILE / PAGE;
const WHOLE: u16 = u16::MAX;

/// What the harvest needs of the platform.
pub(crate) trait Os: Protect {
    /// The 4 KiB pages of `[at, at + len)` written since the last call,
    /// resetting them (`GetWriteWatch` with reset). False: the range is not
    /// write-watched (then it is taken whole).
    fn write_watch(&mut self, at: usize, len: usize, out: &mut Vec<usize>) -> bool;
    /// Reads title memory `[at, at + dst.len())`. `checked`: the range may
    /// hold memory that is not there (what cannot be read reads as zeros);
    /// else it is known present (pages found written). Whether all could.
    fn read(&mut self, at: usize, dst: &mut [u8], checked: bool) -> bool;
    /// Write watching failed for `[at, at + len)` (diagnostics only).
    fn unwatched(&mut self, at: usize, len: usize) {
        let _ = (at, len);
    }
}

/// One copy of the sync list: ring bytes to mirror bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SyncCopy {
    pub ring: u64,
    pub mirror: u64,
    pub len: u64,
}

/// A finished harvest's plan.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    pub copies: Vec<SyncCopy>,
    pub runs: Vec<PageRun>,
    pub bytes: u64,
    /// Tiles looked at; of them diffed against "last sent".
    pub tiles: u64,
    pub diffed: u64,
    /// Tiles taken whole, by why: write watching failed for their range,
    /// a view guard fault, forced (put back, or asked).
    pub whole_unwatched: u64,
    pub whole_views: u64,
    pub whole_forced: u64,
    /// Tiles with every 4 KiB part written (write watching said so).
    pub all_parts: u64,
    /// Title tiles with copies in this plan (to put back if it is not sent).
    pub touched: Vec<u64>,
    /// The harvest's epoch (its undo entries carry it).
    pub epoch: u64,
    /// Instruments (2.8b): where its card tiles and copies came from.
    pub counts: instr::PlanCounts,
}

/// The upload ring's space: a byte range handed out in order and given back
/// when the batch that read it has landed.
pub(crate) struct Ring {
    size: u64,
    /// Next free byte (mod size) and bytes in use.
    head: u64,
    used: u64,
    /// Per harvest: its epoch and the bytes it took (in order).
    taken: std::collections::VecDeque<(u64, u64)>,
    current: u64,
}

impl Ring {
    pub fn new(size: u64) -> Ring {
        Ring { size, head: 0, used: 0, taken: Default::default(), current: 0 }
    }

    /// `len` bytes (16-aligned): the offset. None: no room now. A piece
    /// never wraps; the end left over before a wrap counts as taken.
    pub fn alloc(&mut self, len: u64) -> Option<u64> {
        let len = len.next_multiple_of(16);
        let mut skip = 0;
        if self.head + len > self.size {
            skip = self.size - self.head;
        }
        if self.used + skip + len > self.size {
            return None;
        }
        let at = (self.head + skip) % self.size;
        self.head = (at + len) % self.size;
        self.used += skip + len;
        self.current += skip + len;
        Some(at)
    }

    /// The harvest of `epoch` is over: what it took is given back at [`landed`](Self::landed).
    pub fn close(&mut self, epoch: u64) {
        self.taken.push_back((epoch, std::mem::take(&mut self.current)));
    }

    /// Batches up to harvest `epoch` have landed: their bytes are free.
    pub fn landed(&mut self, epoch: u64) {
        while let Some(&(e, n)) = self.taken.front() {
            if e > epoch {
                break;
            }
            self.used -= n;
            self.taken.pop_front();
        }
    }

    pub fn used(&self) -> u64 {
        self.used
    }

    /// Whether bytes of harvests the line took (up to epoch `taken`) are
    /// still out: only their landing can free room (a harvest nobody took
    /// yet frees nothing by waiting).
    pub fn in_flight(&self, taken: u64) -> bool {
        self.taken.front().is_some_and(|&(e, _)| e <= taken)
    }
}

/// Readback staging's space: pieces handed out and given back one by one
/// (first fit), as entries come and go in any order.
pub(crate) struct Staging {
    size: u64,
    /// Free pieces: start → length.
    free: BTreeMap<u64, u64>,
}

impl Staging {
    pub fn new(size: u64) -> Staging {
        Staging { size, free: BTreeMap::from([(0, size)]) }
    }

    /// `len` bytes (16-aligned): the offset, or None.
    pub fn alloc(&mut self, len: u64) -> Option<u64> {
        let len = len.max(1).next_multiple_of(16);
        let (&at, &n) = self.free.iter().find(|e| *e.1 >= len)?;
        self.free.remove(&at);
        if n > len {
            self.free.insert(at + len, n - len);
        }
        Some(at)
    }

    /// Gives back a piece from [`alloc`](Self::alloc) of `len` bytes.
    pub fn free(&mut self, at: u64, len: u64) {
        let mut len = len.max(1).next_multiple_of(16);
        let mut at = at;
        debug_assert!(at + len <= self.size);
        if let Some((&next, &n)) = self.free.range(at + len..).next()
            && next == at + len
        {
            self.free.remove(&next);
            len += n;
        }
        if let Some((&prev, &n)) = self.free.range(..at).next_back()
            && prev + n == at
        {
            self.free.remove(&prev);
            at = prev;
            len += n;
        }
        self.free.insert(at, len);
    }

    pub fn free_bytes(&self) -> u64 {
        self.free.values().sum()
    }
}

/// Where harvested bytes go: the ring's memory (mapped upload memory on the
/// card side, a vector in tests).
pub(crate) trait RingMemory {
    fn bytes(&mut self, at: u64, len: u64) -> &mut [u8];
}

impl RingMemory for Vec<u8> {
    fn bytes(&mut self, at: u64, len: u64) -> &mut [u8] {
        &mut self[at as usize..(at + len) as usize]
    }
}

/// The memory spine's state: the directory, physical pages, forced tiles,
/// card-written tiles. One per core (`super::spine`); tests make their own.
pub(crate) struct Spine {
    pub dir: Directory,
    pub physical: Mutex<Physical>,
    /// Title tile addresses forced dirty (whole) → who forced them (bits of
    /// [`Src`]; instruments only).
    forced: Mutex<BTreeMap<u64, u32>>,
    /// Title tiles the card writes → the bytes last sent to the mirror
    /// (none yet: taken at the next harvest) and its undo log.
    card: Mutex<HashMap<u64, CardTile>>,
    /// Every landing to come belongs to a batch sent after this harvest
    /// epoch (landings come in send order): undo entries up to it are let go.
    landed_after: std::sync::atomic::AtomicU64,
    /// Harvests done by this spine (the stamps of [`Both`]).
    seq: std::sync::atomic::AtomicU64,
    /// Mirror tiles tracked ([`Spine::track`]) → how many ask (each carries
    /// the directory's tracked bit while any does).
    tracked: Mutex<HashMap<u64, u32>>,
    /// Card tiles some live translation writes, or whose written range's
    /// readback has not landed ([`super::narrow`]): their sync copies stay
    /// exact byte runs; others may be joined ([`join`]).
    in_flight: Mutex<super::narrow::InFlight>,
    /// Whether card tiles with no write in flight join their sync runs
    /// (`VICTORY_SYNC_JOIN=1`; off by default, taken overnight in 2.8: "in
    /// flight" knows only translation's writes, so a card write told to the
    /// spine any other way, as the spine proof's mixed page does, is joined
    /// over before its result lands).
    pub(crate) join_gaps: bool,
    /// Held to read by a harvest's reads of title memory, to write by a free
    /// (`title_memory_freeing`): nothing is freed under a read.
    pub freeing: RwLock<()>,
}

impl Spine {
    pub fn new(capacity: u64) -> Spine {
        Spine {
            dir: Directory::new(capacity),
            physical: Mutex::new(Physical::default()),
            forced: Mutex::new(BTreeMap::new()),
            card: Mutex::new(HashMap::new()),
            tracked: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(super::narrow::InFlight::default()),
            join_gaps: std::env::var("VICTORY_SYNC_JOIN").is_ok_and(|v| v == "1"),
            landed_after: std::sync::atomic::AtomicU64::new(0),
            seq: std::sync::atomic::AtomicU64::new(0),
            freeing: RwLock::new(()),
        }
    }

    pub fn physical(&self) -> std::sync::MutexGuard<'_, Physical> {
        self.physical.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Tiles of `[at, at + len)` dirty whole at the next harvest (`why`:
    /// who asks, counted).
    pub fn force(&self, at: u64, len: u64, why: Src) {
        if len == 0 {
            return;
        }
        let mut f = self.forced.lock().unwrap_or_else(|e| e.into_inner());
        let tiles = at / TILE..at.saturating_add(len).div_ceil(TILE);
        instr::by(By::Asked, why, tiles.end - tiles.start);
        for tile in tiles {
            *f.entry(tile * TILE).or_insert(0) |= why.bit();
        }
    }

    /// `Card::bind_many` bound tiles: what the title holds there goes up at
    /// the next harvest. `done`: the title ranges asked for, as whole tiles
    /// `[a, b)`; `new`: the runs of them bound in this call (title address,
    /// bytes, whole tiles). Today every tile of `done` is forced and its view
    /// pages marked dirty, bound before or not; with `only_new`
    /// (`VICTORY_BIND_FORCE_NEW=1`) only the tiles of `new` are. Counted
    /// apart either way (`bind_new`, `bind_again`, `bind_again_skipped`).
    pub fn bound_now(&self, done: &[(u64, u64)], new: &[(u64, u64)], only_new: bool) {
        let fresh: std::collections::HashSet<u64> =
            new.iter().flat_map(|&(at, len)| (at / TILE..(at + len).div_ceil(TILE)).map(|t| t * TILE)).collect();
        for &(at, len) in new {
            self.force(at, len, Src::BindNew);
            if only_new {
                self.physical().all_dirty(at as usize, len as usize);
            }
        }
        for &(a, b) in done {
            // The runs of the range that were bound before this call.
            let mut t = a;
            while t < b {
                if fresh.contains(&t) {
                    t += TILE;
                    continue;
                }
                let s = t;
                while t < b && !fresh.contains(&t) {
                    t += TILE;
                }
                if only_new {
                    instr::add(instr::N::BindAgainSkipped, (t - s) / TILE);
                } else {
                    self.force(s, t - s, Src::BindAgain);
                }
            }
            if !only_new {
                self.physical().all_dirty(a as usize, (b - a) as usize);
            }
        }
    }

    /// Tracks the tiles of `[at, at + len)`: the harvest finds their dirty
    /// pages (write watching, view guards) and hands them to the subscribers
    /// in [`Plan::runs`] like bound tiles, but copies nothing to the mirror
    /// for them unless they are bound too. Counted per **mirror** tile (the
    /// tracked bit lives there): the mirror tiles counted are returned, and
    /// [`untrack`](Self::untrack) takes exactly them back, whatever the
    /// regions became meanwhile. Their pages are dirty at the next harvest
    /// (the subscriber takes what they hold now). Tiles outside any live
    /// region are left out (`None` if none was in one).
    pub fn track(&self, at: u64, len: u64) -> Option<Vec<u64>> {
        if len == 0 {
            return None;
        }
        let mut tiles = Vec::new();
        let mut t = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        for tile in at / TILE..at.saturating_add(len).div_ceil(TILE) {
            let Some(m) = self.dir.mirror_of(tile * TILE) else { continue };
            let m = m / TILE;
            tiles.push(m);
            let n = t.entry(m).or_insert(0);
            *n += 1;
            if *n == 1 {
                self.dir.set_tracked(m, true);
            }
        }
        drop(t);
        if tiles.is_empty() {
            return None;
        }
        let (a, b) = (at / TILE * TILE, at.saturating_add(len).div_ceil(TILE) * TILE);
        self.force(a, b - a, Src::Track);
        self.physical().all_dirty(a as usize, (b - a) as usize);
        Some(tiles)
    }

    /// Undoes one [`track`](Self::track): the mirror tiles it returned.
    pub fn untrack(&self, mirror_tiles: &[u64]) {
        let mut t = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        for &m in mirror_tiles {
            let Some(n) = t.get_mut(&m) else { continue };
            *n -= 1;
            if *n == 0 {
                t.remove(&m);
                self.dir.set_tracked(m, false);
            }
        }
    }

    /// Title tiles tracked now.
    pub fn tracked_tiles(&self) -> usize {
        self.tracked.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// The card writes `[at, at + len)` (a UAV, a copy destination, a
    /// storing root view): its tiles keep "last sent" from the next harvest
    /// on. To be told before the first list that writes them runs (at
    /// translation), so that harvest still sees the mirror equal to title
    /// memory where the title did not write.
    pub fn card_writes(&self, at: u64, len: u64) {
        if len == 0 {
            return;
        }
        let mut c = self.card.lock().unwrap_or_else(|e| e.into_inner());
        for tile in at / TILE..at.saturating_add(len).div_ceil(TILE) {
            c.entry(tile * TILE).or_default();
        }
    }

    /// Whether title tile `tile` is forced dirty (tests).
    #[cfg(test)]
    pub fn is_forced(&self, tile: u64) -> bool {
        self.forced.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&(tile / TILE * TILE))
    }

    /// A write over `[at, at + len)` is in flight (`true`: from a live
    /// translation or a readback taken; `false`: it went or landed).
    pub fn in_flight(&self, at: u64, len: u64, add: bool) {
        let mut f = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if add {
            f.add(at, len);
        } else {
            f.sub(at, len);
        }
    }

    /// Whether a list told [`Self::card_writes`] any tile of `[at, at + len)`.
    pub fn card_written(&self, at: u64, len: u64) -> bool {
        if len == 0 {
            return false;
        }
        let c = self.card.lock().unwrap_or_else(|e| e.into_inner());
        if c.is_empty() {
            return false;
        }
        (at / TILE..at.saturating_add(len).div_ceil(TILE)).any(|tile| c.contains_key(&(tile * TILE)))
    }

    /// Title memory `[at, at + len)` shows something else, or nothing: the
    /// "last sent" of its tiles goes (taken again at the next harvest, after
    /// the tile goes up whole).
    pub fn forget_sent(&self, at: u64, len: u64, why: Src) {
        let mut c = self.card.lock().unwrap_or_else(|e| e.into_inner());
        if c.is_empty() {
            return;
        }
        let (first, last) = (at / TILE, at.saturating_add(len).div_ceil(TILE));
        // (Counted: tiles that had a "last sent" to drop.)
        let mut dropped = 0u64;
        if last - first > c.len() as u64 {
            for (t, s) in c.iter_mut() {
                if (first..last).contains(&(t / TILE)) {
                    dropped += u64::from(s.sent.is_some());
                    s.sent = None;
                    s.undo.clear();
                }
            }
        } else {
            for tile in first..last {
                if let Some(s) = c.get_mut(&(tile * TILE)) {
                    dropped += u64::from(s.sent.is_some());
                    s.sent = None;
                    s.undo.clear();
                }
            }
        }
        if dropped != 0 {
            instr::by(By::Forgot, why, dropped);
        }
    }

    /// Card results over `[at, at + len)` will not be read back (their
    /// readback was lost or never recorded): the tiles go up **whole** from
    /// title memory at the next harvest, with no "last sent" to diff against
    /// (a diff would leave the card's bytes in the mirror and a stale "last
    /// sent"). The card's results there are lost; mirror, "last sent" and
    /// title memory agree again.
    pub fn resend(&self, at: u64, len: u64, why: Src) {
        self.forget_sent(at, len, why);
        self.force(at, len, why);
    }

    /// The landing of card results `bytes` (read back from the mirror after
    /// their batch) at title address `at`. Where a tile keeps "last sent",
    /// only the bytes that differ from it are the card's: they are stored
    /// (`store`) and "last sent" takes them, under one lock, so the harvest
    /// that sees the store sends nothing for it, and a later title store of
    /// the old value differs and goes up. The other dwords are not stored, so
    /// a title store made to them while the batch ran is kept (and goes up
    /// with the next harvest). Where a tile has no "last sent" (not said to
    /// be card-written, or not taken yet), everything is stored. Returns the
    /// bytes stored.
    ///
    /// `after`: the newest harvest whose sync list ran before the batch
    /// ([`super::Harvest::through`] of the batch's own take). A later
    /// harvest may have sent bytes of the tile before this landing (a title
    /// store made while the batch ran, harvested for the next batch): the
    /// tile's undo log gives "last sent" as it was when the batch ran, so
    /// only bytes the card changed are stored, and bytes a later harvest sent
    /// are left alone (title memory, "last sent" and the mirror all hold the
    /// title's store; if the card wrote the same byte, that was a race and
    /// the title's later store wins). Landings come in the order their
    /// batches were sent (one host queue), and a batch's entries in the order
    /// they were recorded. Memory the spine no longer knows (freed) is
    /// skipped. shortcut: if a later harvest sent the tile whole (no "last
    /// sent" before it: a remap), or the tile has no "last sent", the chunk
    /// is stored whole and "last sent" is left as it is, so the next harvest
    /// brings the card's bytes back to the mirror; a title store made during
    /// the batch to other bytes of it is lost.
    pub fn land(&self, at: u64, bytes: &[u8], after: u64, mut store: impl FnMut(u64, &[u8])) -> u64 {
        self.landed_after.fetch_max(after, std::sync::atomic::Ordering::AcqRel);
        let mut c = self.card.lock().unwrap_or_else(|e| e.into_inner());
        let end = at + bytes.len() as u64;
        let (mut a, mut stored) = (at, 0u64);
        while a < end {
            let tile = a / TILE * TILE;
            let to = (tile + TILE).min(end);
            let now = &bytes[(a - at) as usize..(to - at) as usize];
            let (off, len) = ((a - tile) as usize, now.len());
            if self.dir.mirror_of(tile).is_none() {
                a = to;
                continue;
            }
            match c.get_mut(&tile) {
                Some(CardTile { sent: Some(sent), undo, .. }) => {
                    undo.retain(|u| u.epoch > after);
                    let sent = &mut sent[off..off + len];
                    if undo.iter().any(|u| u.whole) {
                        store(a, now);
                        stored += len as u64;
                        a = to;
                        continue;
                    }
                    // "Last sent" when the batch ran, and which bytes later harvests sent.
                    let mut then = sent.to_vec();
                    let mut later = vec![false; len];
                    for u in undo.iter().rev() {
                        let (f, t) = (u.at as usize, u.at as usize + u.old.len());
                        let (f2, t2) = (f.max(off), t.min(off + len));
                        if f2 < t2 {
                            then[f2 - off..t2 - off].copy_from_slice(&u.old[f2 - f..t2 - f]);
                            later[f2 - off..t2 - off].fill(true);
                        }
                    }
                    for (x, y) in differing(now, &then) {
                        let mut i = x;
                        while i < y {
                            if later[i] {
                                i += 1;
                                continue;
                            }
                            let j = (i..y).find(|&k| later[k]).unwrap_or(y);
                            store(a + i as u64, &now[i..j]);
                            sent[i..j].copy_from_slice(&now[i..j]);
                            stored += (j - i) as u64;
                            i = j;
                        }
                    }
                }
                _ => {
                    store(a, now);
                    stored += len as u64;
                }
            }
            a = to;
        }
        stored
    }

    /// Batches sent up to harvest `epoch` have landed (`memory::landed`):
    /// undo entries up to it are not needed any more.
    pub fn landed(&self, epoch: u64) {
        self.landed_after.fetch_max(epoch, std::sync::atomic::Ordering::AcqRel);
    }

    /// A plan's copies were lost (the sync list was not recorded): its tiles
    /// are forced, and what it changed in card tiles' "last sent" is undone
    /// from their undo logs, so the next harvest sends exactly those bytes
    /// again (no whole send over card results that have not landed yet).
    pub fn put_back(&self, plan: &Plan) {
        let mut c = self.card.lock().unwrap_or_else(|e| e.into_inner());
        for &t in &plan.touched {
            if let Some(ct) = c.get_mut(&t) {
                while ct.undo.last().is_some_and(|u| u.epoch == plan.epoch) {
                    let u = ct.undo.pop().expect("checked");
                    match (&mut ct.sent, u.whole) {
                        (_, true) => ct.sent = None,
                        (Some(sent), false) => sent[u.at as usize..u.at as usize + u.old.len()].copy_from_slice(&u.old),
                        (None, false) => {}
                    }
                }
            }
        }
        drop(c);
        for &t in &plan.touched {
            self.force(t, TILE, Src::PutBack);
        }
    }

    pub fn card_tiles(&self) -> usize {
        self.card.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Card-written tiles per 1 GiB mirror window (instruments; tiles of
    /// memory the directory no longer knows are left out).
    pub fn card_windows(&self) -> Vec<(u64, u64)> {
        let tiles: Vec<u64> = self.card.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
        instr::windows(tiles.into_iter().filter_map(|t| self.dir.mirror_of(t)))
    }

    /// Whether card tile `tile` shows a physical page, whether that page is
    /// shown at two or more bound tiles, and whether two or more of those
    /// are card tiles (`is_card`).
    fn view_kind(&self, p: &Physical, tile: u64, is_card: impl Fn(u64) -> bool) -> (bool, bool, bool) {
        let Some(page) = p.page_at(tile as usize) else { return (false, false, false) };
        let (mut bound, mut cards) = (0, 0);
        for &a in p.aliases(page) {
            if self.bound_mirror(a as u64).is_some() {
                bound += 1;
                cards += u32::from(is_card(a as u64));
            }
        }
        (true, bound >= 2, bound >= 2 && cards >= 2)
    }

    /// The "both" set's sizes and the card tiles in view memory (instruments;
    /// once a second).
    pub fn both(&self) -> BothGauges {
        let now = self.seq.load(std::sync::atomic::Ordering::Relaxed) as u32;
        let mut g = BothGauges::default();
        let tiles: std::collections::HashSet<u64> = {
            let c = self.card.lock().unwrap_or_else(|e| e.into_inner());
            for ct in c.values() {
                for k in 0..PARTS as usize {
                    let (d, ch) = (ct.both.dirty[k], ct.both.changed[k]);
                    for (i, hit) in [d != 0, ch != 0, within(d, now, RECENT), within(ch, now, RECENT)].into_iter().enumerate() {
                        g.sets[i] += u64::from(hit) * PAGE;
                    }
                }
            }
            c.keys().copied().collect()
        };
        // (The card lock is let go first: a harvest takes the two in turn, never together.)
        let p = self.physical();
        for &t in &tiles {
            let (view, alias, alias_card) = self.view_kind(&p, t, |a| tiles.contains(&a));
            g.view_tiles += u64::from(view);
            g.view_alias_tiles += u64::from(alias);
            g.view_alias_card_tiles += u64::from(alias_card);
        }
        g
    }

    /// What the readback ranges `(address, bytes)` of a harvest cover of the
    /// "both" set and of view memory (instruments; changes nothing).
    pub fn readback_counts(&self, ranges: &[(u64, u64)]) -> ReadbackCounts {
        let now = self.seq.load(std::sync::atomic::Ordering::Relaxed) as u32;
        let mut n = ReadbackCounts::default();
        // Card tiles the ranges touch, with the ranges' bytes on each.
        let mut on: Vec<(u64, u64)> = Vec::new();
        {
            let c = self.card.lock().unwrap_or_else(|e| e.into_inner());
            for &(at, len) in ranges {
                n.decl += len;
                let end = at.saturating_add(len);
                let mut a = at;
                while a < end {
                    let tile = a / TILE * TILE;
                    let to = (tile + TILE).min(end);
                    if let Some(ct) = c.get(&tile) {
                        on.push((tile, to - a));
                        let mut x = a;
                        while x < to {
                            let k = ((x - tile) / PAGE) as usize;
                            let y = (tile + (k as u64 + 1) * PAGE).min(to);
                            let (d, ch) = (ct.both.dirty[k], ct.both.changed[k]);
                            n.dirty_ever += u64::from(d != 0) * (y - x);
                            n.changed_ever += u64::from(ch != 0) * (y - x);
                            n.changed_recent += u64::from(within(ch, now, RECENT)) * (y - x);
                            for (i, w) in DIRTY_WINDOWS.into_iter().enumerate() {
                                n.dirty_within[i] += u64::from(within(d, now, w)) * (y - x);
                            }
                            x = y;
                        }
                    }
                    a = to;
                }
            }
        }
        if !on.is_empty() {
            let p = self.physical();
            for (tile, bytes) in on {
                let (view, alias, _) = self.view_kind(&p, tile, |_| false);
                n.view += u64::from(view) * bytes;
                n.view_alias += u64::from(alias) * bytes;
            }
        }
        n
    }

    /// The mirror place of title tile `tile` if it is bound.
    fn bound_mirror(&self, tile: u64) -> Option<u64> {
        let m = self.dir.mirror_of(tile)?;
        self.dir.is_bound(m / TILE).then_some(m)
    }

    /// Whether the harvest looks at title tile `tile`: bound or tracked.
    fn watched(&self, tile: u64) -> bool {
        self.dir.mirror_of(tile).is_some_and(|m| self.dir.is_watched(m / TILE))
    }

    /// One harvest into `ring` / `memory`. `room` is called when the ring is
    /// full: it waits for landings and says whether to try again (false: the
    /// rest of the harvest is put back for the next one).
    pub fn harvest(
        &self,
        epoch: u64,
        os: &mut impl Os,
        ring: &Mutex<Ring>,
        memory: &mut impl RingMemory,
        mut room: impl FnMut() -> bool,
    ) -> Plan {
        let _reads = self.freeing.read().unwrap_or_else(|e| e.into_inner());
        // (Instruments: this harvest's stamp for the "both" set.)
        let seq = (self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1) as u32;
        // Once `room` says no, the ring stays full for this harvest: every
        // later tile that does not fit is put back at once. (Before, each one
        // asked again, and the caller slept a millisecond per ask: with tens
        // of thousands of dirty tiles at a scene load, one harvest took
        // minutes and the line stood at its harvest gate; run s28i-pic.)
        let mut full = false;
        let mut room = move || {
            if full {
                return false;
            }
            full = !room();
            !full
        };
        // Tile → dirty parts.
        let mut tiles: BTreeMap<u64, u16> = BTreeMap::new();
        let mut whole_unwatched = 0u64;
        // 1. Write-watched regions, their bound (or tracked) runs.
        let mut pages = Vec::new();
        for r in self.dir.live() {
            if r.kind != RegionKind::Watched {
                continue;
            }
            let (m0, m1) = (r.mirror / TILE, r.mirror_of(r.end()) / TILE);
            let mut t = m0;
            while t < m1 {
                if !self.dir.is_watched(t) {
                    t += 1;
                    continue;
                }
                let s = t;
                while t < m1 && self.dir.is_watched(t) {
                    t += 1;
                }
                let at = r.start + (s - m0) * TILE;
                let len = (t - s) * TILE;
                pages.clear();
                if os.write_watch(at as usize, len as usize, &mut pages) {
                    for &p in &pages {
                        let p = p as u64;
                        *tiles.entry(p / TILE * TILE).or_default() |= 1 << ((p % TILE) / PAGE);
                    }
                } else {
                    // Write watching cannot see this range. Tiles that show a
                    // view's page are the guards' (step 2: a write faults and
                    // marks the page dirty; mapped memory cannot be
                    // write-watched at all), so they are left to them; only
                    // the rest goes up whole. (Before, a 194 MB mapped range
                    // at the house went up whole at every harvest: ~2,960
                    // tiles, 4-6 GB a frame.)
                    os.unwatched(at as usize, len as usize);
                    let p = self.physical();
                    for k in 0..len / TILE {
                        let t = at + k * TILE;
                        if p.page_at(t as usize).is_some() {
                            continue;
                        }
                        whole_unwatched += 1;
                        tiles.insert(t, WHOLE);
                    }
                }
            }
        }
        // 2. View memory (guard, then read below).
        let views = {
            let mut p = self.physical();
            p.take_dirty(os, |a| self.watched(a as u64))
        };
        let mut whole_views = 0u64;
        // (Instruments: which tiles came from a view guard, which forced.)
        let mut from_views: std::collections::HashSet<u64> = std::collections::HashSet::new();
        for (_, addrs) in &views {
            for &a in addrs {
                whole_views += 1;
                tiles.insert(a as u64, WHOLE);
                from_views.insert(a as u64);
            }
        }
        // 3. Forced (read with a look at what is there: a forced tile may
        // hold pages never committed).
        let mut checked: BTreeSet<u64> = BTreeSet::new();
        let mut whole_forced = 0u64;
        let mut counts = instr::PlanCounts::default();
        let mut forced_by: HashMap<u64, u32> = HashMap::new();
        // (Instruments: the parts the title dirtied of tiles that are forced too.)
        let mut title_parts: HashMap<u64, u16> = HashMap::new();
        for (t, why) in std::mem::take(&mut *self.forced.lock().unwrap_or_else(|e| e.into_inner())) {
            if self.watched(t) {
                whole_forced += 1;
                if let Some(m) = tiles.insert(t, WHOLE) {
                    title_parts.insert(t, m);
                }
                checked.insert(t);
                forced_by.insert(t, why);
                for (k, n) in counts.forced_taken.iter_mut().enumerate() {
                    *n += u64::from(why & (1 << k) != 0);
                }
            }
        }
        // 4. Read into the ring. Card-written tiles with no "last sent" yet
        // take it now, written or not.
        let all_parts = tiles.values().filter(|&&m| m == WHOLE).count() as u64;
        let mut plan = Plan { epoch, whole_unwatched, whole_views, whole_forced, all_parts, counts, ..Plan::default() };
        let landed_after = self.landed_after.load(std::sync::atomic::Ordering::Acquire);
        // Card tiles with a write in flight, as one snapshot: live
        // translations and readbacks taken (`in_flight`), and ranges handed
        // over at send that no harvest took yet (`narrow::pending_tiles`,
        // read under the in-flight lock: a batch handed after it was still
        // alive then, so its translation is counted). Taken before the card
        // lock, and the in-flight lock let go at once: translations and
        // landings never wait on a harvest's reads or ring room.
        let busy: std::collections::HashSet<u64> = {
            let f = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            let mut b = f.tiles();
            b.extend(super::narrow::pending_tiles());
            b
        };
        {
            let card = self.card.lock().unwrap_or_else(|e| e.into_inner());
            for (&t, ct) in card.iter() {
                if ct.sent.is_none() {
                    tiles.entry(t).or_insert(0);
                }
            }
        }
        let mut scratch = vec![0u8; TILE as usize];
        let mut put_back: Vec<(u64, u16)> = Vec::new();
        let mut alloc = |len: u64, plan: &mut Plan, room: &mut dyn FnMut() -> bool| -> Option<u64> {
            loop {
                if let Some(at) = ring.lock().unwrap_or_else(|e| e.into_inner()).alloc(len) {
                    plan.bytes += len;
                    return Some(at);
                }
                if !room() {
                    return None;
                }
            }
        };
        for (&tile, &mask) in &tiles {
            let Some(mirror) = self.bound_mirror(tile) else { continue };
            plan.tiles += 1;
            let copies_before = plan.copies.len();
            // The card lock per tile, and never while waiting for ring room
            // (a landing needs it, and only landings free ring room): a card
            // tile that finds the ring full goes up at the next harvest.
            let mut card = self.card.lock().unwrap_or_else(|e| e.into_inner());
            if !card.contains_key(&tile) {
                drop(card);
                if !self.copy_parts(tile, mirror, mask, checked.contains(&tile), os, memory, &mut plan, &mut alloc, &mut room) {
                    put_back.push((tile, mask));
                }
                if plan.copies.len() > copies_before {
                    plan.touched.push(tile);
                }
                continue;
            }
            match card.get_mut(&tile) {
                Some(CardTile { sent: Some(sent), undo, both }) => {
                    plan.diffed += 1;
                    // (Instruments: how the tile came here.)
                    let origin = match forced_by.get(&tile) {
                        Some(&why) => {
                            for (k, n) in plan.counts.forced_diffed.iter_mut().enumerate() {
                                *n += u64::from(why & (1 << k) != 0);
                            }
                            0
                        }
                        None if from_views.contains(&tile) => 1,
                        None => 2,
                    };
                    plan.counts.diffed[origin] += 1;
                    let mut last_dword = None;
                    undo.retain(|u| u.epoch > landed_after);
                    // Only what differs from what the mirror was last sent.
                    for (p0, p1) in part_runs(mask) {
                        let (from, to) = ((p0 * PAGE) as usize, (p1 * PAGE) as usize);
                        os.read(tile as usize + from, &mut scratch[from..to], checked.contains(&tile));
                    }
                    let mut runs = changed(&scratch, sent, mask);
                    // (Instruments, the "both" set: parts the title dirtied,
                    // parts with a changed byte.)
                    let by_title = if forced_by.contains_key(&tile) { title_parts.get(&tile).copied().unwrap_or(0) } else { mask };
                    for (k, d) in both.dirty.iter_mut().enumerate() {
                        if by_title & (1 << k) != 0 {
                            *d = seq;
                        }
                    }
                    for &(a, b) in &runs {
                        for at in &mut both.changed[a / PAGE as usize..=(b - 1) / PAGE as usize] {
                            *at = seq;
                        }
                    }
                    if self.join_gaps && !busy.contains(&tile) {
                        runs = join(&runs, mask);
                    }
                    for (a, b) in runs {
                        let len = (b - a) as u64;
                        let Some(at) = alloc(len, &mut plan, &mut || false) else {
                            put_back.push((tile, mask));
                            break;
                        };
                        memory.bytes(at, len).copy_from_slice(&scratch[a..b]);
                        undo.push(Undo { epoch, at: a as u32, old: sent[a..b].into(), whole: false });
                        sent[a..b].copy_from_slice(&scratch[a..b]);
                        plan.copies.push(SyncCopy { ring: at, mirror: mirror + a as u64, len });
                        plan.counts.diffed_copies[origin] += 1;
                        plan.counts.card_copy(a, b, &mut last_dword);
                    }
                }
                Some(ct @ CardTile { sent: None, .. }) => {
                    // First harvest since the card was said to write it (or
                    // since the tile showed something else): the whole tile
                    // goes up from one read, and those same bytes are "last
                    // sent". (Two reads would let a title write between them
                    // into "last sent" without reaching the mirror.)
                    os.read(tile as usize, &mut scratch, true);
                    let Some(at) = alloc(TILE, &mut plan, &mut || false) else {
                        put_back.push((tile, WHOLE));
                        continue;
                    };
                    memory.bytes(at, TILE).copy_from_slice(&scratch);
                    plan.copies.push(SyncCopy { ring: at, mirror, len: TILE });
                    plan.counts.card_first += 1;
                    plan.counts.card_copy(0, TILE as usize, &mut None);
                    ct.sent = Some(scratch.clone().into_boxed_slice());
                    ct.undo.retain(|u| u.epoch > landed_after);
                    ct.undo.push(Undo { epoch, at: 0, old: Box::new([]), whole: true });
                }
                None => {}
            }
            drop(card);
            if plan.copies.len() > copies_before {
                plan.touched.push(tile);
            }
        }
        if !put_back.is_empty() {
            let mut f = self.forced.lock().unwrap_or_else(|e| e.into_inner());
            for &(t, _) in &put_back {
                *f.entry(t).or_insert(0) |= Src::RingFull.bit();
            }
            plan.counts.ring_full = put_back.len() as u64;
            instr::by(By::Asked, Src::RingFull, put_back.len() as u64);
        }
        ring.lock().unwrap_or_else(|e| e.into_inner()).close(epoch);
        instr::plan(&plan.counts, plan.copies.len());
        // Tracked tiles that are not bound were never copied: they are
        // handed out here alone (for the subscribers).
        plan.runs = runs_of(tiles.iter().filter(|&(&t, &m)| m != 0 && self.watched(t)).map(|(&t, _)| t));
        plan
    }

    /// Copies the dirty parts of `tile` whole into the ring; false if the
    /// ring had no room (nothing of the tile copied, the caller puts it back).
    #[allow(clippy::too_many_arguments)]
    fn copy_parts(
        &self,
        tile: u64,
        mirror: u64,
        mask: u16,
        checked: bool,
        os: &mut impl Os,
        memory: &mut impl RingMemory,
        plan: &mut Plan,
        alloc: &mut impl FnMut(u64, &mut Plan, &mut dyn FnMut() -> bool) -> Option<u64>,
        room: &mut dyn FnMut() -> bool,
    ) -> bool {
        // One piece of the ring for the tile, so a tile goes up whole or not at all.
        let runs = part_runs(mask);
        let total: u64 = runs.iter().map(|(p0, p1)| (p1 - p0) * PAGE).sum();
        let Some(mut at) = alloc(total, plan, room) else { return false };
        for (p0, p1) in runs {
            let len = (p1 - p0) * PAGE;
            os.read((tile + p0 * PAGE) as usize, memory.bytes(at, len), checked);
            plan.copies.push(SyncCopy { ring: at, mirror: mirror + p0 * PAGE, len });
            at += len;
        }
        true
    }
}

/// The runs of set bits of a 16-part mask: (first part, past the last).
fn part_runs(mask: u16) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut p = 0;
    while p < PARTS {
        if mask & (1 << p) == 0 {
            p += 1;
            continue;
        }
        let s = p;
        while p < PARTS && mask & (1 << p) != 0 {
            p += 1;
        }
        out.push((s, p));
    }
    out
}

/// Byte runs of the masked parts where `now` differs from `sent`. Exact,
/// never joined across equal bytes: an equal byte may hold a card result in
/// the mirror not landed yet, and a send of it would undo that result.
pub(crate) fn changed(now: &[u8], sent: &[u8], mask: u16) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (p0, p1) in part_runs(mask) {
        let (from, to) = ((p0 * PAGE) as usize, (p1 * PAGE) as usize);
        for (a, b) in differing(&now[from..to], &sent[from..to]) {
            match out.last_mut() {
                Some((_, e)) if *e == from + a => *e = from + b,
                _ => out.push((from + a, from + b)),
            }
        }
    }
    out
}

/// Gaps shorter than this between changed runs of a tile with no write in
/// flight are sent along (equal bytes).
const JOIN_GAP: usize = 256;
/// A 4 KiB part with more changed runs than this goes up whole.
const JOIN_RUNS: usize = 8;

/// Changed runs of a card tile with **no write in flight** joined across
/// equal bytes: there the mirror holds "last sent" (every card result has
/// landed into it), so sending an equal byte changes nothing. Within each
/// dirty part, a part of more than [`JOIN_RUNS`] runs goes whole, else gaps
/// under [`JOIN_GAP`] are closed; runs never reach into a part that is not
/// dirty (its bytes were not read). A tile with a write in flight must keep
/// [`changed`]'s exact runs.
pub(crate) fn join(runs: &[(usize, usize)], mask: u16) -> Vec<(usize, usize)> {
    let page = PAGE as usize;
    let mut out: Vec<(usize, usize)> = Vec::new();
    for p in 0..PARTS as usize {
        if mask & (1 << p) == 0 {
            continue;
        }
        let (from, to) = (p * page, (p + 1) * page);
        let mine: Vec<(usize, usize)> =
            runs.iter().filter(|&&(a, b)| a < to && b > from).map(|&(a, b)| (a.max(from), b.min(to))).collect();
        if mine.is_empty() {
            continue;
        }
        let part: Vec<(usize, usize)> = if mine.len() > JOIN_RUNS {
            vec![(from, to)]
        } else {
            let mut j: Vec<(usize, usize)> = Vec::new();
            for (a, b) in mine {
                match j.last_mut() {
                    Some((_, e)) if a - *e < JOIN_GAP => *e = b,
                    _ => j.push((a, b)),
                }
            }
            j
        };
        for (a, b) in part {
            match out.last_mut() {
                Some((_, e)) if *e == a => *e = b,
                _ => out.push((a, b)),
            }
        }
    }
    out
}

/// A card-written tile: "last sent", and what harvests changed in it since
/// the oldest landing still to come ([`Spine::land`]).
#[derive(Default)]
struct CardTile {
    sent: Option<Box<[u8]>>,
    undo: Vec<Undo>,
    /// Instruments (2.8b, the "both" set): what the title did to its parts.
    both: Both,
}

/// Per 4 KiB part of a card tile, the harvest (the spine's count of them,
/// from 1; 0: never) that last found it **dirty** by the title's hand (write
/// watching, or a view guard, which reports all 16 parts; a forced tile's
/// parts do not count unless the title dirtied them too) and that last found
/// a **changed** byte in it (the diff against "last sent", however the tile
/// came to the harvest). Kept from the tile's first diff on, through a
/// dropped "last sent". Counted only (`Spine::both`, `Spine::readback_counts`).
#[derive(Default)]
struct Both {
    dirty: [u32; PARTS as usize],
    changed: [u32; PARTS as usize],
}

/// Harvests a part stays "recent" after it was last dirty or changed.
pub(crate) const RECENT: u32 = 300;

/// Whether stamp `at` (a harvest count, 0: never) is within `window`
/// harvests of `now`.
fn within(at: u32, now: u32, window: u32) -> bool {
    at != 0 && now.wrapping_sub(at) < window
}

/// Gauges of the "both" set and of card tiles in view memory (instruments).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BothGauges {
    /// Bytes of the 4 KiB parts of card tiles that were ever dirty by the
    /// title, ever changed, dirty within [`RECENT`] harvests, changed within.
    pub sets: [u64; 4],
    /// Card tiles that show a physical page (view memory); of them, those
    /// whose page is shown at two or more **bound** tiles; of those, where
    /// two or more of the bound tiles are card tiles.
    pub view_tiles: u64,
    pub view_alias_tiles: u64,
    pub view_alias_card_tiles: u64,
}

/// What a harvest's readback ranges cover (instruments), in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReadbackCounts {
    /// The ranges' bytes.
    pub decl: u64,
    /// Of them, bytes in parts of card tiles the title ever dirtied, ever
    /// changed, changed within [`RECENT`] harvests.
    pub dirty_ever: u64,
    pub changed_ever: u64,
    pub changed_recent: u64,
    /// In parts dirty within the last 60, 300 ([`RECENT`]) and 1500 harvests.
    pub dirty_within: [u64; 3],
    /// On card tiles in view memory; on those whose page is shown at two or
    /// more bound tiles.
    pub view: u64,
    pub view_alias: u64,
}

/// The windows of [`ReadbackCounts::dirty_within`], in harvests.
pub(crate) const DIRTY_WINDOWS: [u32; 3] = [60, RECENT, 1500];

/// A harvest (`epoch`) changed "last sent" at `at`: the bytes before. `whole`:
/// the tile went up whole with no "last sent" before.
struct Undo {
    epoch: u64,
    at: u32,
    old: Box<[u8]>,
    whole: bool,
}

/// Byte runs where `now` differs from `sent` (exact: an equal byte is never
/// in a run, so neither the landing nor a harvest stores over it).
fn differing(now: &[u8], sent: &[u8]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    let n = now.len();
    let mut i = 0;
    while i < n {
        // Equal 64-byte lines, then equal 8-byte words, are skipped at once.
        if i % 64 == 0 && i + 64 <= n && now[i..i + 64] == sent[i..i + 64] {
            i += 64;
            continue;
        }
        if i % 8 == 0 && i + 8 <= n && now[i..i + 8] == sent[i..i + 8] {
            i += 8;
            continue;
        }
        if now[i] != sent[i] {
            match out.last_mut() {
                Some((_, b)) if *b == i => *b = i + 1,
                _ => out.push((i, i + 1)),
            }
        }
        i += 1;
    }
    out
}

/// Tile addresses (in order) as runs.
fn runs_of(tiles: impl Iterator<Item = u64>) -> Vec<PageRun> {
    let mut out: Vec<PageRun> = Vec::new();
    for t in tiles {
        match out.last_mut() {
            Some(r) if r.address + u64::from(r.tiles) * TILE == t && r.tiles < u32::MAX => r.tiles += 1,
            _ => out.push(PageRun { address: t, tiles: 1 }),
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Title memory as a map of tiles, with write watching and protection.
    #[derive(Default)]
    pub(crate) struct FakeOs {
        pub mem: HashMap<u64, Vec<u8>>,
        pub watched: HashSet<u64>,
        pub readonly: HashSet<usize>,
        /// Ranges write watching fails for (mapped memory).
        pub unwatchable: Vec<(u64, u64)>,
    }

    impl FakeOs {
        pub fn write(&mut self, at: u64, bytes: &[u8]) {
            for (i, b) in bytes.iter().enumerate() {
                let a = at + i as u64;
                self.mem.entry(a / TILE * TILE).or_insert_with(|| vec![0; TILE as usize])[(a % TILE) as usize] = *b;
                self.watched.insert(a / PAGE * PAGE);
            }
        }
    }

    impl Protect for FakeOs {
        fn protect(&mut self, at: usize, _len: usize, readonly: bool) -> bool {
            if readonly {
                self.readonly.insert(at);
            } else {
                self.readonly.remove(&at);
            }
            true
        }
    }

    impl Os for FakeOs {
        fn write_watch(&mut self, at: usize, len: usize, out: &mut Vec<usize>) -> bool {
            let (a, b) = (at as u64, (at + len) as u64);
            if self.unwatchable.iter().any(|&(u0, u1)| u0 < b && a < u1) {
                return false;
            }
            let hit: Vec<u64> = self.watched.iter().copied().filter(|p| (a..b).contains(p)).collect();
            for p in hit {
                self.watched.remove(&p);
                out.push(p as usize);
            }
            true
        }
        fn read(&mut self, at: usize, dst: &mut [u8], _checked: bool) -> bool {
            for (i, d) in dst.iter_mut().enumerate() {
                let a = at as u64 + i as u64;
                *d = self.mem.get(&(a / TILE * TILE)).map_or(0, |t| t[(a % TILE) as usize]);
            }
            true
        }
    }

    /// The mirror as bytes, with the plan applied as the sync list would.
    pub(crate) fn apply(mirror: &mut [u8], ring: &[u8], plan: &Plan) {
        for c in &plan.copies {
            mirror[c.mirror as usize..(c.mirror + c.len) as usize]
                .copy_from_slice(&ring[c.ring as usize..(c.ring + c.len) as usize]);
        }
    }

    fn setup() -> (Spine, FakeOs, Mutex<Ring>, Vec<u8>) {
        let s = Spine::new(64 * TILE);
        (s, FakeOs::default(), Mutex::new(Ring::new(32 * TILE)), vec![0; 32 * TILE as usize])
    }

    /// 2.8b, the bind switch: by default a bind forces every tile of its
    /// ranges, bound before or not; with `only_new` only those bound now.
    #[test]
    fn a_bind_forces_all_its_tiles_or_only_the_new_ones() {
        let at = 0x100_0000u64;
        for only_new in [false, true] {
            let s = Spine::new(64 * TILE);
            s.dir.add(at, 4 * TILE, RegionKind::Watched).unwrap();
            // Tiles 0 and 3 were bound before; this call bound 1 and 2.
            s.dir.bind_mark(0, 4);
            s.bound_now(&[(at, at + 4 * TILE)], &[(at + TILE, 2 * TILE)], only_new);
            let forced: Vec<bool> = (0..4).map(|k| s.is_forced(at + k * TILE)).collect();
            assert_eq!(forced, if only_new { [false, true, true, false] } else { [true; 4] }, "only_new {only_new}");
            // The harvest says who forced them.
            let (mut os, ring, mut mem) = (FakeOs::default(), Mutex::new(Ring::new(32 * TILE)), vec![0; 32 * TILE as usize]);
            let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
            assert_eq!(p.counts.forced_taken[Src::BindNew as usize], 2);
            assert_eq!(p.counts.forced_taken[Src::BindAgain as usize], if only_new { 0 } else { 2 });
            assert_eq!(p.whole_forced, if only_new { 2 } else { 4 });
        }
    }

    /// 2.8b: a bind marks view pages dirty over the whole range by default,
    /// over the new tiles only with the switch.
    #[test]
    fn a_bind_marks_view_pages_dirty_where_it_forces() {
        let at = 0x100_0000u64;
        for only_new in [false, true] {
            let s = Spine::new(64 * TILE);
            let mut os = FakeOs::default();
            s.dir.add(at, 2 * TILE, RegionKind::Pool).unwrap();
            s.dir.bind_mark(0, 2);
            s.physical().view(at as usize, 2 * TILE as usize, 1, 0);
            // (The views' first dirtiness is taken.)
            s.physical().take_dirty(&mut os, |_| true);
            s.bound_now(&[(at, at + 2 * TILE)], &[(at + TILE, TILE)], only_new);
            let dirty: Vec<usize> = s.physical().take_dirty(&mut os, |_| true).into_iter().flat_map(|(_, a)| a).collect();
            assert_eq!(dirty.contains(&(at as usize)), !only_new, "only_new {only_new}");
            assert!(dirty.contains(&((at + TILE) as usize)));
        }
    }

    /// 2.8b: the plan says how each diffed card tile came to the harvest
    /// and how long its copies are.
    #[test]
    fn a_plan_counts_its_card_tiles_by_origin_and_its_runs() {
        let (s, mut os, ring, mut mem) = setup();
        let at = 0x100_0000u64;
        s.dir.add(at, 2 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 2);
        s.card_writes(at, 2 * TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!((p.counts.card_first, p.counts.runs), (2, [0, 0, 0, 0, 2]), "both go up whole first");
        // Tile 0: the title writes bytes 4..7 and 100..120 (write-watched).
        // Tile 1: forced, with one byte changed.
        os.write(at + 4, &[1, 2, 3]);
        os.write(at + 100, &[5; 20]);
        os.write(at + TILE + 9, &[7]);
        s.force(at + TILE, 1, Src::Other);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.counts.diffed, [1, 0, 1], "one forced, one write-watched");
        assert_eq!(p.counts.diffed_copies, [1, 0, 2]);
        assert_eq!(p.counts.runs, [2, 0, 1, 0, 0]);
        assert_eq!(p.counts.card_copy_bytes, 24);
        // Dword 1; dwords 25..=29; dword 2 of the other tile.
        assert_eq!((p.counts.scatter_dwords, p.counts.scatter_bytes), (1 + 5 + 1, 24));
        assert_eq!(p.counts.forced_diffed[Src::Other as usize], 1);
        assert_eq!(p.counts.ring_full, 0);
    }

    /// 2.8b, the "both" set: parts the title dirtied and parts the diff
    /// found changed, ever and lately, and what readback ranges cover of them.
    #[test]
    fn the_both_set_keeps_what_the_title_dirtied_and_changed() {
        let (s, mut os, ring, mut mem) = setup();
        let at = 0x100_0000u64;
        s.dir.add(at, 2 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 2);
        s.card_writes(at, 2 * TILE);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!(s.both().sets, [0; 4], "the first whole send counts nothing");
        // Part 1 written with a new value; part 3 with the value it held.
        os.write(at + 5000, &[1]);
        os.write(at + 3 * PAGE + 7, &[0]);
        s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(s.both().sets, [2 * PAGE, PAGE, 2 * PAGE, PAGE]);
        // A forced tile whose bytes changed with no write seen: changed, not dirty.
        os.mem.entry(at + TILE).or_insert_with(|| vec![0; TILE as usize])[9] = 4;
        s.force(at + TILE, 1, Src::Other);
        s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(s.both().sets, [2 * PAGE, 2 * PAGE, 2 * PAGE, 2 * PAGE]);
        // A forced tile the title also wrote: the parts it wrote are dirty.
        os.write(at + TILE + 2 * PAGE, &[0]);
        s.force(at + TILE, 1, Src::Other);
        s.harvest(4, &mut os, &ring, &mut mem, || false);
        assert_eq!(s.both().sets[0], 3 * PAGE);
        // Ranges: 100 bytes at the end of part 0 (never dirty) and 100 of part 1; all of part 3;
        // 50 bytes of the other tile's part 0 (changed only); memory that is no card tile.
        let n = s.readback_counts(&[(at + PAGE - 100, 200), (at + 3 * PAGE, PAGE), (at + TILE, 50), (0x900_0000, 64)]);
        assert_eq!(n.decl, 200 + PAGE + 50 + 64);
        assert_eq!((n.dirty_ever, n.changed_ever, n.changed_recent), (100 + PAGE, 100 + 50, 100 + 50));
        assert_eq!(n.dirty_within, [100 + PAGE; 3]);
        assert_eq!((n.view, n.view_alias), (0, 0));
        // 70 harvests on: outside the 60 window; 300 on: recent no more, ever still.
        for e in 5..75 {
            s.harvest(e, &mut os, &ring, &mut mem, || false);
        }
        assert_eq!(s.readback_counts(&[(at + PAGE, PAGE)]).dirty_within, [0, PAGE, PAGE]);
        for e in 75..305 {
            s.harvest(e, &mut os, &ring, &mut mem, || false);
        }
        assert_eq!(s.both().sets, [3 * PAGE, 2 * PAGE, 0, 0]);
        let n = s.readback_counts(&[(at + PAGE, PAGE)]);
        assert_eq!((n.dirty_within, n.changed_recent, n.changed_ever), ([0, 0, PAGE], 0, PAGE));
    }

    /// 2.8b: card tiles in view memory, those with bound aliases, and a view
    /// guard's fault as all 16 parts dirty.
    #[test]
    fn the_both_set_knows_view_tiles_and_their_bound_aliases() {
        let (s, mut os, ring, mut mem) = setup();
        let base = 0x200_0000u64;
        s.dir.add(base, 4 * TILE, RegionKind::Pool).unwrap();
        // Tiles 0, 1 and 2 bound; tiles 0, 2 and 3 show one page, tile 1 another alone.
        s.dir.bind_mark(0, 3);
        {
            let mut p = s.physical();
            p.view(base as usize, TILE as usize, 5, 0);
            p.view((base + TILE) as usize, TILE as usize, 5, TILE);
            p.view((base + 2 * TILE) as usize, 2 * TILE as usize, 5, 0);
        }
        s.card_writes(base, 2 * TILE);
        let g = s.both();
        assert_eq!((g.view_tiles, g.view_alias_tiles, g.view_alias_card_tiles), (2, 1, 0), "tile 0 has one bound alias, no card tile");
        s.card_writes(base + 2 * TILE, TILE);
        let g = s.both();
        assert_eq!((g.view_tiles, g.view_alias_tiles, g.view_alias_card_tiles), (3, 2, 2));
        let n = s.readback_counts(&[(base + 10, 20), (base + TILE, 30)]);
        assert_eq!((n.decl, n.view, n.view_alias), (50, 50, 20));
        // The views' first harvest (whole sends), then a write fault on tile 0's page.
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        os.write(base, &[1]);
        os.write(base + 2 * TILE, &[1]);
        assert!(s.physical().write_fault(base as usize, &mut os));
        s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(s.both().sets, [2 * TILE, 2 * PAGE, 2 * TILE, 2 * PAGE], "both aliases: 16 parts dirty, one changed");
    }

    #[test]
    fn only_written_pages_of_bound_tiles_go_up() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, 4 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 2);
        os.write(0x100_0000 + 5000, &[1, 2, 3]);
        os.write(0x100_0000 + 3 * TILE, &[9]); // unbound tile
        let plan = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!(plan.copies, vec![SyncCopy { ring: 0, mirror: PAGE, len: PAGE }]);
        assert_eq!(mem[5000 - PAGE as usize..][..3], [1, 2, 3]);
        assert_eq!(plan.runs, vec![PageRun { address: 0x100_0000, tiles: 1 }]);
        let again = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(again.copies.is_empty(), "reset by the first");
    }

    /// A watched region write watching cannot see (mapped memory): tiles
    /// that show a view's page are left to the guards (only a write fault
    /// sends them); the rest go up whole every time.
    #[test]
    fn an_unwatchable_range_leaves_view_tiles_to_the_guards() {
        let (s, mut os, ring, mut mem) = setup();
        let base = 0x100_0000u64;
        s.dir.add(base, 3 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 3);
        os.unwatchable.push((base, base + 3 * TILE));
        // Tiles 0 and 1 show pages of a section; tile 2 shows none.
        s.physical().view(base as usize, 2 * TILE as usize, 7, 0);
        let first = s.harvest(1, &mut os, &ring, &mut mem, || false);
        let _ = first; // the views' first harvest sends them (newly shown)
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        let sent: Vec<u64> = p.copies.iter().map(|c| c.mirror).collect();
        assert_eq!(sent, vec![2 * TILE], "only the tile no view shows goes up whole: {sent:?}");
        assert_eq!(p.whole_unwatched, 1);
        // A guarded view page the title writes goes up through its fault.
        assert!(s.physical().write_fault(base as usize + 100, &mut os));
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        let mut sent: Vec<u64> = p.copies.iter().map(|c| c.mirror).collect();
        sent.sort_unstable();
        assert_eq!(sent, vec![0, 2 * TILE], "{sent:?}");
    }

    #[test]
    fn tracked_tiles_are_handed_out_and_never_copied() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, 4 * TILE, RegionKind::Watched).unwrap();
        // Tile 2 tracked (a texture), tile 0 bound, tile 3 neither.
        let first = s.track(0x100_0000 + 2 * TILE, TILE).unwrap();
        s.dir.bind_mark(0, 1);
        // Tracking forces the tiles: the first harvest hands them out whole.
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert!(p.copies.is_empty(), "nothing bound was written: {:?}", p.copies);
        assert_eq!(p.runs, vec![PageRun { address: 0x100_0000 + 2 * TILE, tiles: 1 }]);
        os.write(0x100_0000 + 2 * TILE + 8, &[5]);
        os.write(0x100_0000 + 3 * TILE, &[6]);
        os.write(0x100_0000, &[7]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.copies.len(), 1, "only the bound tile goes up");
        assert_eq!(p.copies[0].mirror, 0);
        assert_eq!(
            p.runs,
            vec![PageRun { address: 0x100_0000, tiles: 1 }, PageRun { address: 0x100_0000 + 2 * TILE, tiles: 1 }]
        );
        // Two asked, one let go: still tracked; both let go: not.
        let second = s.track(0x100_0000 + 2 * TILE, 16).unwrap();
        s.untrack(&first);
        let _ = s.harvest(3, &mut os, &ring, &mut mem, || false);
        os.write(0x100_0000 + 2 * TILE, &[1]);
        assert_eq!(s.harvest(4, &mut os, &ring, &mut mem, || false).runs.len(), 1);
        s.untrack(&second);
        os.write(0x100_0000 + 2 * TILE, &[2]);
        assert!(s.harvest(5, &mut os, &ring, &mut mem, || false).runs.is_empty());
        assert_eq!(s.tracked_tiles(), 0);
        // Outside every region: refused.
        assert!(s.track(0x900_0000, TILE).is_none());
    }

    #[test]
    fn a_mixed_page_keeps_the_cards_bytes() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        os.write(0x100_0000, &[7; 64]);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.bytes, TILE, "the tile once more, as last sent");
        apply(&mut mirror, &mem, &p);
        // The card writes bytes 100..104 (in the mirror only).
        mirror[100..104].copy_from_slice(&[0xAA; 4]);
        // The title writes bytes 0..4 of the same page.
        os.write(0x100_0000, &[1, 1, 1, 1]);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.diffed, 1);
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[0..4], [1, 1, 1, 1]);
        assert_eq!(mirror[100..104], [0xAA; 4], "the card's bytes stay");
        assert_eq!(mirror[4..64], [7; 60]);
    }

    #[test]
    fn a_same_value_rewrite_reaches_the_mirror() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        // The card bumps a counter at 0 (mirror only), read back and landed.
        mirror[0..4].copy_from_slice(&[5, 0, 0, 0]);
        let back = mirror[..TILE as usize].to_vec();
        let stored = s.land(0x100_0000, &back, 1, |a, b| os.write(a, b));
        assert_eq!(stored, 1, "only the card's byte is stored");
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(p.copies.is_empty(), "the landing's store goes nowhere");
        // The title resets it to 0.
        os.write(0x100_0000, &[0; 4]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[0..4], [0; 4], "the title's reset is the last store");
    }

    #[test]
    fn the_landing_keeps_title_stores_to_bytes_the_card_did_not_change() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        // While the batch runs the card writes bytes 8..12 and the title 100..104.
        mirror[8..12].copy_from_slice(&[9; 4]);
        os.write(0x100_0000 + 100, &[7; 4]);
        let back = mirror[..TILE as usize].to_vec();
        s.land(0x100_0000, &back, 1, |a, b| os.write(a, b));
        assert_eq!(os.mem[&0x100_0000][8..12], [9; 4], "the card's bytes landed");
        assert_eq!(os.mem[&0x100_0000][100..104], [7; 4], "the title's store is kept");
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[100..104], [7; 4], "and goes up");
        assert_eq!(mirror[8..12], [9; 4]);
    }

    #[test]
    fn a_landing_leaves_what_a_later_harvest_sent() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        // Batch A (sent after harvest 1) writes 8..12 on the card; meanwhile the
        // title stores 100..104, and harvest 2 (for batch B) sends it.
        mirror[8..12].copy_from_slice(&[9; 4]);
        let back = mirror[..TILE as usize].to_vec(); // A's read-back, before B's sync
        os.write(0x100_0000 + 100, &[7; 4]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        // A lands now, after harvest 2 went out: its stale 100..104 must not land.
        let stored = s.land(0x100_0000, &back, 1, |a, b| os.write(a, b));
        assert_eq!(stored, 4, "only the card's bytes");
        assert_eq!(os.mem[&0x100_0000][100..104], [7; 4], "the title's store is kept");
        assert_eq!(os.mem[&0x100_0000][8..12], [9; 4]);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert!(p.copies.is_empty(), "last sent agrees with the mirror");
        assert_eq!(mirror[100..104], [7; 4]);
        // And a later same-value store still goes up.
        os.write(0x100_0000 + 8, &[0; 4]);
        let p = s.harvest(4, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[8..12], [0; 4]);
    }

    #[test]
    fn a_byte_both_wrote_in_one_batch_ends_as_the_titles_everywhere() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        // The card writes byte 20 = 9 while the title stores byte 20 = 7, sent by harvest 2.
        mirror[20] = 9;
        let back = mirror[..TILE as usize].to_vec();
        os.write(0x100_0000 + 20, &[7]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        assert_eq!(s.land(0x100_0000, &back, 1, |a, b| os.write(a, b)), 0);
        assert_eq!((os.mem[&0x100_0000][20], mirror[20]), (7, 7), "title and mirror agree");
        assert!(s.harvest(3, &mut os, &ring, &mut mem, || false).copies.is_empty());
    }

    #[test]
    fn an_undo_entry_goes_once_the_batches_before_it_landed() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        os.write(0x100_0000 + 4, &[1]);
        s.harvest(2, &mut os, &ring, &mut mem, || false);
        // A batch sent after harvest 2 lands: harvest 2's entry is older than it.
        let mut got = Vec::new();
        s.land(0x100_0000, &[0, 0, 0, 0, 2], 2, |a, b| got.push((a, b.to_vec())));
        assert_eq!(got, vec![(0x100_0004, vec![2])], "the card's byte, over the title's older one");
    }

    #[test]
    fn a_put_back_undoes_its_own_last_sent_and_resends_exactly() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        // A batch writes byte 30 on the card; the title stores byte 10; harvest 2's
        // sync list is lost.
        mirror[30] = 9;
        let back = mirror[..TILE as usize].to_vec();
        os.write(0x100_0000 + 10, &[5]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        s.put_back(&p);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.copies.len(), 1, "exactly the title's byte again, not the tile whole");
        apply(&mut mirror, &mem, &p);
        s.land(0x100_0000, &back, 1, |a, b| os.write(a, b));
        assert_eq!((mirror[10], mirror[30]), (5, 9), "the card's byte survives in the mirror");
        assert_eq!((os.mem[&0x100_0000][10], os.mem[&0x100_0000][30]), (5, 9));
        assert!(s.harvest(4, &mut os, &ring, &mut mem, || false).copies.is_empty());
    }

    #[test]
    fn a_landing_in_freed_memory_stores_nothing() {
        let s = Spine::new(64 * TILE);
        assert_eq!(s.land(0x900_0000, &[1; 8], 0, |_, _| panic!("stored into memory nobody knows")), 0);
    }

    #[test]
    fn a_landing_after_a_whole_resend_stores_whole() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.forget_sent(0x100_0000, TILE, Src::Other);
        s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(s.land(0x100_0000, &[0; 16], 1, |_, _| {}), 16, "the limit: whole");
    }

    #[test]
    fn a_landing_where_no_last_sent_is_kept_stores_everything() {
        let s = Spine::new(64 * TILE);
        s.dir.add(0x100_0000, 2 * TILE, RegionKind::Watched).unwrap();
        let mut got = Vec::new();
        let n = s.land(0x100_0000 + TILE - 8, &[1; 16], 0, |a, b| got.push((a, b.len())));
        assert_eq!(n, 16);
        assert_eq!(got, vec![(0x100_0000 + TILE - 8, 8), (0x100_0000 + TILE, 8)], "split at the tile");
    }

    #[test]
    fn differing_runs_are_exact_bytes() {
        let sent = [0u8; 70];
        let mut now = sent;
        now[1] = 1;
        now[5] = 1;
        now[69] = 1;
        assert_eq!(differing(&now, &sent), vec![(1, 2), (5, 6), (69, 70)]);
    }

    #[test]
    fn aliases_take_the_page_at_every_bound_address() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x200_0000, 4 * TILE, RegionKind::Pool).unwrap();
        s.dir.bind_mark(0, 4);
        {
            let mut p = s.physical();
            p.view(0x200_0000, TILE as usize, 5, 0);
            p.view(0x200_0000 + 2 * TILE as usize, TILE as usize, 5, 0);
        }
        os.write(0x200_0000, &[3; 8]);
        os.write(0x200_0000 + 2 * TILE, &[3; 8]); // same physical bytes
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[0..8], [3; 8]);
        assert_eq!(mirror[2 * TILE as usize..][..8], [3; 8]);
        assert!(os.readonly.contains(&0x200_0000) && os.readonly.contains(&(0x200_0000 + 2 * TILE as usize)));
        // A write through the second alias (the fault is what tells).
        os.write(0x200_0000, &[4; 8]);
        os.write(0x200_0000 + 2 * TILE, &[4; 8]);
        assert!(s.physical().write_fault(0x200_0000 + 2 * TILE as usize, &mut os));
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[0..8], [4; 8], "the other alias's tile too");
        assert_eq!(mirror[2 * TILE as usize..][..8], [4; 8]);
    }

    #[test]
    fn a_full_ring_puts_the_rest_back() {
        let s = Spine::new(64 * TILE);
        let (mut os, ring, mut mem) = (FakeOs::default(), Mutex::new(Ring::new(5 * PAGE)), vec![0; 5 * PAGE as usize]);
        s.dir.add(0x100_0000, 4 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 4);
        for k in 0..4 {
            os.write(0x100_0000 + k * TILE, &[1; 64]);
            os.write(0x100_0000 + k * TILE + TILE - 1, &[1]);
        }
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.bytes, 4 * PAGE, "two tiles of two parts fit, the third does not");
        let (ring, mut mem) = (Mutex::new(Ring::new(4 * TILE)), vec![0; 4 * TILE as usize]);
        assert_eq!(p.counts.ring_full, 2, "counted");
        let q = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(q.counts.forced_taken[Src::RingFull as usize], 2, "and said to be the ring's");
        assert_eq!(q.copies.len(), 2, "the two put back go up whole (forced)");
        assert_eq!(q.bytes, 2 * TILE);
    }

    /// A range whose readback is lost goes up whole at the next harvest,
    /// though title memory did not change there (a forced card tile alone
    /// would be diffed against "last sent" and send nothing, leaving the
    /// card's bytes in the mirror and "last sent" stale).
    #[test]
    fn a_lost_readback_sends_its_tiles_whole() {
        let (s, mut os, ring, mut mem) = setup();
        let tile = 0x100_0000u64;
        s.dir.add(tile, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        os.write(tile, &[3u8; 64]);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.card_writes(tile, TILE);
        s.harvest(2, &mut os, &ring, &mut mem, || false);
        s.resend(tile + 100, 8, Src::Other);
        let plan = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(plan.copies.iter().map(|c| c.len).sum::<u64>(), TILE, "the whole tile");
    }

    /// A full ring is asked about once a harvest: after `room` says no,
    /// every other tile is put back without asking (a harvest of many tiles
    /// must not wait once per tile).
    #[test]
    fn a_full_ring_is_asked_about_once() {
        let s = Spine::new(64 * TILE);
        let (mut os, ring, mut mem) = (FakeOs::default(), Mutex::new(Ring::new(PAGE)), vec![0; PAGE as usize]);
        s.dir.add(0x100_0000, 16 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 16);
        for k in 0..16 {
            os.write(0x100_0000 + k * TILE, &[1; 64]);
        }
        let asked = std::cell::Cell::new(0);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || {
            asked.set(asked.get() + 1);
            false
        });
        assert_eq!(p.copies.len(), 1, "one part fits");
        assert_eq!(asked.get(), 1, "asked once, not once per tile");
    }

    #[test]
    fn forced_tiles_go_up_whole_and_last_sent_is_taken_again_after_a_remap() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.force(0x100_0000, 1, Src::Other);
        s.forget_sent(0x100_0000, 1, Src::Other);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.bytes, TILE);
        assert_eq!(p.diffed, 0);
    }

    #[test]
    fn last_sent_is_taken_from_the_bytes_sent() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.card_writes(0x100_0000, TILE);
        os.write(0x100_0000 + 8, &[5; 4]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.copies.len(), 1);
        assert_eq!(p.bytes, TILE, "the whole tile, once");
        // Same bytes again: nothing to send.
        os.write(0x100_0000 + 8, &[5; 4]);
        assert!(s.harvest(3, &mut os, &ring, &mut mem, || false).copies.is_empty());
    }

    #[test]
    fn join_closes_short_gaps_and_takes_busy_parts_whole_within_dirty_parts() {
        // Part 0: two runs 100 apart (joined), one 300 further (kept apart).
        // Part 1: ten runs (whole). Part 2 not dirty: a run ending at part 1's
        // end is not carried into it.
        let mut runs = vec![(10, 20), (120, 130), (430, 440)];
        for k in 0..10 {
            runs.push((4096 + k * 100, 4096 + k * 100 + 3));
        }
        let mask = 0b011;
        assert_eq!(join(&runs, mask), vec![(10, 130), (430, 440), (4096, 8192)]);
        assert_eq!(join(&[(4000, 4096), (4096, 4100)], 0b11), vec![(4000, 4100)], "joined across a part edge");
        assert!(join(&[(10, 20)], 0b10).is_empty(), "nothing outside the dirty parts");
    }

    /// A range handed over at send and not yet taken by a harvest counts as
    /// in flight: its tile keeps exact runs (its batch's results may be in
    /// the mirror with its translation gone already).
    #[test]
    fn a_handed_range_not_yet_taken_keeps_exact_runs() {
        let (s, mut os, ring, mut mem) = setup();
        let tile = 0x300_0000u64;
        s.dir.add(tile, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        os.write(tile, &[0u8; 64]);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.card_writes(tile, TILE);
        s.harvest(2, &mut os, &ring, &mut mem, || false);
        super::super::narrow::handed([std::sync::Arc::new(vec![(tile + 40, 8)])]);
        os.write(tile + 10, &[1, 1]);
        os.write(tile + 100, &[2, 2]);
        let plan = s.harvest(3, &mut os, &ring, &mut mem, || false);
        // Ours taken back; anything else handed meanwhile is given back.
        let taken = super::super::narrow::take_handed();
        assert!(taken.iter().any(|r| r.contains(&(tile + 40, 8))));
        super::super::narrow::handed(taken.into_iter().filter(|r| !r.contains(&(tile + 40, 8))));
        let spans: Vec<(u64, u64)> = plan.copies.iter().map(|c| (c.mirror % TILE, c.len)).collect();
        assert_eq!(spans, vec![(10, 2), (100, 2)], "exact runs while a handed range waits for its readback");
    }

    /// A tile with a write in flight keeps exact runs; the same tile with
    /// none in flight gets its gaps joined.
    #[test]
    fn only_tiles_with_no_write_in_flight_are_joined() {
        for in_flight in [true, false] {
            let (mut s, mut os, ring, mut mem) = setup();
            s.join_gaps = true;
            let tile = 0x100_0000u64;
            s.dir.add(tile, TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, 1);
            os.write(tile, &[0u8; 64]);
            s.harvest(1, &mut os, &ring, &mut mem, || false);
            s.card_writes(tile, TILE);
            s.harvest(2, &mut os, &ring, &mut mem, || false);
            if in_flight {
                s.in_flight(tile, 64, true);
            }
            os.write(tile + 10, &[1, 1]);
            os.write(tile + 100, &[2, 2]);
            let plan = s.harvest(3, &mut os, &ring, &mut mem, || false);
            let spans: Vec<(u64, u64)> = plan.copies.iter().map(|c| (c.mirror % TILE, c.len)).collect();
            if in_flight {
                assert_eq!(spans, vec![(10, 2), (100, 2)], "exact runs while a write is in flight");
            } else {
                assert_eq!(spans, vec![(10, 92)], "joined across the equal bytes");
            }
        }
    }

    #[test]
    fn changed_runs_are_exact_bytes_of_the_masked_parts() {
        let sent = vec![0u8; TILE as usize];
        let mut now = sent.clone();
        now[8] = 1;
        now[9] = 1;
        now[40] = 1;
        now[4095] = 1;
        now[4096] = 1;
        now[4096 + 500] = 1;
        assert_eq!(changed(&now, &sent, WHOLE), vec![(8, 10), (40, 41), (4095, 4097), (4596, 4597)]);
        assert_eq!(changed(&now, &sent, 0b10), vec![(4096, 4097), (4596, 4597)]);
    }

    #[test]
    fn staging_pieces_come_back_in_any_order() {
        let mut s = Staging::new(1024);
        let a = s.alloc(100).unwrap();
        let b = s.alloc(200).unwrap();
        let c = s.alloc(300).unwrap();
        assert_eq!((a, b, c), (0, 112, 320));
        s.free(b, 200);
        assert_eq!(s.alloc(150), Some(112), "first fit, in the hole");
        s.free(a, 100);
        s.free(c, 300);
        s.free(112, 150);
        assert_eq!(s.free_bytes(), 1024);
        assert_eq!(s.alloc(1024), Some(0), "merged whole again");
    }

    #[test]
    fn the_ring_gives_back_what_landed() {
        let mut r = Ring::new(100 * 16);
        assert_eq!(r.alloc(60 * 16), Some(0));
        r.close(1);
        assert_eq!(r.alloc(50 * 16), None, "60 of 100 in use");
        r.landed(1);
        // A piece never wraps: the 40 left at the end are skipped (and count as taken).
        assert_eq!(r.alloc(50 * 16), Some(0));
        assert_eq!(r.used(), 90 * 16);
        r.close(2);
        assert_eq!(r.alloc(20 * 16), None);
        r.landed(2);
        assert_eq!(r.used(), 0);
        assert_eq!(r.alloc(20 * 16), Some(50 * 16));
    }
}
