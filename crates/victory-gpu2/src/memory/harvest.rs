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
//! With the scatter pass on ([`Spine::set_scatter`], `VICTORY_SCATTER`), a
//! card tile's runs of at most [`SCATTER_RUN`] bytes do not become copies:
//! they become masked dword records ([`super::scatter`]), gathered per 1 GiB
//! mirror window and put into the ring as one piece a window
//! ([`Plan::scatter`]); the sync list applies them with one dispatch a window
//! after its copies. Longer runs and first whole sends stay copies. "Last
//! sent" and the undo log follow every run alike. A tile goes whole or not
//! at all: the ring room for its records is reserved and its long runs'
//! pieces taken before anything of it is committed.
//!
//! With the card-side compare on ([`Spine::set_compare`], `VICTORY_COMPARE`;
//! [`super::compare`]), a card tile takes a slot of the reference `R` at its
//! first whole send, and every copy of ours into its mirror tile is made
//! into its slot too ([`Plan::refs`]: the whole send, long runs, and every
//! run when the scatter pass is off; scatter records are stored into `R` by
//! the scatter shader, through the slot table the whole send's list writes).
//! The readback step then compares what it can on the card
//! ([`Spine::compare_split`]) and lands found blocks whole
//! ([`Spine::land_compared`]).
//!
//! Every reset and guard comes before the read, so a write during the harvest
//! is seen by the next one. Copies to one tile never overlap within a
//! harvest, so the sync list can run them in any order.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, RwLock};

use super::compare::{self, TileRef};
use super::directory::{Directory, RegionKind};
use super::held::{At, Held, Watched};
use super::instr::{self, By, Src};
use super::physical::{Physical, Protect};
use super::{PAGE, PageRun, TILE, TileParts};

mod check;
mod seal;
mod slim;
pub(crate) use slim::{Run, Store};
mod cards;
pub(crate) mod landsplit;
mod merge;
pub(crate) mod quiet;
pub(crate) use merge::{ACK_BYTES, AUDIT_TILES, AckPiece, AuditCopy, AuditPick, MergeCopy};
#[cfg(test)]
pub(crate) use merge::{ack_apply, merge_apply};
use cards::{CardMap, Cards};
#[cfg_attr(not(windows), allow(unused_imports))]
pub(crate) use seal::OnFault;
#[cfg(test)]
mod bench;
#[cfg(test)]
mod lanes;
#[cfg(test)]
mod stress;
pub(crate) use seal::{Label, PrivateSeal, SEALED};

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
    /// Whether `[at, at + len)` was written since its write watch was last
    /// reset, without resetting it (the scope check). None: not known.
    fn written(&mut self, at: usize, len: usize) -> Option<bool> {
        let _ = (at, len);
        None
    }
    /// Write watching failed for `[at, at + len)` (diagnostics only).
    fn unwatched(&mut self, at: usize, len: usize) {
        let _ = (at, len);
    }
    /// Seals private tile `[at, at + len)` (2.8d): committed read-write
    /// private memory made no-access, then its write watch asked **without
    /// reset**: a store not yet harvested opens it again ([`PrivateSeal`]).
    fn seal_private(&mut self, at: usize, len: usize) -> PrivateSeal;
    /// Opens a sealed private tile again (read-write); whether done.
    fn unseal_private(&mut self, at: usize, len: usize) -> bool;
    /// Makes private chunk `[at, at + len)` read-only for [`quiet`]: committed read-write private memory, all
    /// of it, made read-only, then its write watch asked **without reset**; a store not yet harvested opens it
    /// again (`Dirty`). As [`seal_private`](Self::seal_private) with read-only for no-access. Opened again by
    /// [`unseal_private`](Self::unseal_private).
    fn quiet_private(&mut self, at: usize, len: usize) -> PrivateSeal {
        let _ = (at, len);
        PrivateSeal::Failed
    }
    /// [`read`](Self::read) for several threads at once (step 4's plain
    /// lanes, 2.8g). None: this platform reads on one thread only (the
    /// harvest then takes no lanes).
    fn shared_read(&self) -> Option<&dyn SharedRead> {
        None
    }
}

/// Reads of title memory that any thread may make ([`Os::shared_read`]).
pub(crate) trait SharedRead: Sync {
    /// As [`Os::read`].
    fn read(&self, at: usize, dst: &mut [u8], checked: bool) -> bool;
}

/// One copy of the sync list: ring bytes to mirror bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SyncCopy {
    pub ring: u64,
    pub mirror: u64,
    pub len: u64,
}

/// One copy of the sync list for the compare's reference: ring bytes to byte
/// `at` of `R` (the second copy of a copy into a card tile with a slot), or
/// (`table`) of the slot tables (a tile's entry, written by the list that
/// carries its whole send).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RefCopy {
    pub ring: u64,
    pub at: u64,
    pub len: u64,
    pub table: bool,
    /// The mirror tile it is for.
    pub mirror: u64,
}

/// The records of one mirror window in a plan: `count` records of 8 bytes
/// from ring byte `ring`, for the window at mirror offset `window`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScatterPiece {
    pub window: u64,
    pub ring: u64,
    pub count: u32,
}

/// Runs of a card tile of at most this many bytes travel as scatter records
/// when the pass is on.
pub(crate) const SCATTER_RUN: usize = 256;

/// A finished harvest's plan.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    pub copies: Vec<SyncCopy>,
    /// Scatter records, one piece of the ring per 1 GiB mirror window that
    /// has any (applied after the copies: a record may share a dword with a
    /// copy).
    pub scatter: Vec<ScatterPiece>,
    /// The copies into the compare's reference and its slot tables (with the
    /// copies, ahead of the records: a record finds its tile's slot in the
    /// table).
    pub refs: Vec<RefCopy>,
    pub runs: Vec<PageRun>,
    /// The dirty 4 KiB parts of every tile of `runs`, in address order (for
    /// the subscribers that look only at what was written).
    pub parts: Vec<TileParts>,
    /// Of `parts`, those this harvest holds only because a pre-round found
    /// them and its subscribers took them ([`Spine::pre_watch`],
    /// [`Spine::early_seen`]): nothing wrote them after that pre-round's
    /// reset (this harvest's own write watch, the view guards and the forced
    /// set did not name them). In address order; a subset of `parts`.
    pub seen: Vec<TileParts>,
    /// Title bytes the plan sends: its copies' lengths and the bytes its
    /// scatter records carry (their runs' lengths; the records themselves
    /// take 8 ring bytes a dword, which is not counted). `page_copy_mb`.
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
    /// Merge mode ([`merge`]): base tiles' dirty parts, uploaded whole and merged on the card against the
    /// base (after the copies and the acks).
    pub merges: Vec<MergeCopy>,
    /// Merge mode: the merges as the card reads them, one piece of the ring a 1 GiB mirror window: `count`
    /// entries of [`merge::ENTRY_BYTES`], one a 4 KiB part ([`merge::entry`]).
    pub merge_lists: Vec<ScatterPiece>,
    /// Merge mode: the acks of the landings since the tiles' last visits (ahead of the merges).
    pub acks: Option<AckPiece>,
    /// Merge mode: base tiles visited with something to send; card tiles visited on today's path because
    /// they have no base slot.
    pub merged: u64,
    pub noslot: u64,
}

impl Plan {
    /// Scatter records in the plan.
    pub fn records(&self) -> u64 {
        self.scatter.iter().map(|p| u64::from(p.count)).sum()
    }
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
    /// Bytes promised to pieces placed later ([`reserve`](Self::reserve)).
    reserved: u64,
    /// Tests: the next [`place`](Self::place) finds no room.
    #[cfg(test)]
    pub(crate) refuse_place: bool,
}

impl Ring {
    pub fn new(size: u64) -> Ring {
        Ring {
            size,
            head: 0,
            used: 0,
            taken: Default::default(),
            current: 0,
            reserved: 0,
            #[cfg(test)]
            refuse_place: false,
        }
    }

    /// `len` bytes (16-aligned): the offset. None: no room now. A piece
    /// never wraps; the end left over before a wrap counts as taken. Room
    /// promised by [`reserve`](Self::reserve) is left alone.
    pub fn alloc(&mut self, len: u64) -> Option<u64> {
        self.take(len, 2 * self.reserved)
    }

    /// Promises `len` bytes (a multiple of 16) to pieces [`place`](Self::place)d
    /// later in this harvest; false: no room. Twice the promised bytes are
    /// kept free: a piece never wraps, and the end skipped before a wrap is
    /// shorter than the piece that did not fit there, so every promised piece
    /// finds room whatever was handed out between.
    pub fn reserve(&mut self, len: u64) -> bool {
        debug_assert!(len.is_multiple_of(16));
        if self.used + 2 * (self.reserved + len) > self.size {
            return false;
        }
        self.reserved += len;
        true
    }

    /// Takes back a promise that will not be placed.
    pub fn unreserve(&mut self, len: u64) {
        self.reserved -= len;
    }

    /// Takes back every promise (the start of a harvest: only a harvest
    /// promises, one at a time, so any promise still there is a dead
    /// harvest's).
    pub fn drop_promises(&mut self) {
        self.reserved = 0;
    }

    /// Bytes promised and not placed (tests).
    #[cfg(test)]
    pub fn promised(&self) -> u64 {
        self.reserved
    }

    /// Places a piece of `len` promised bytes: the offset. (None cannot
    /// happen while callers place what they reserved; they still handle it.)
    pub fn place(&mut self, len: u64) -> Option<u64> {
        self.reserved -= len;
        #[cfg(test)]
        if std::mem::take(&mut self.refuse_place) {
            return None;
        }
        self.take(len, 2 * self.reserved)
    }

    fn take(&mut self, len: u64, keep: u64) -> Option<u64> {
        let len = len.next_multiple_of(16);
        let mut skip = 0;
        if self.head + len > self.size {
            skip = self.size - self.head;
        }
        if self.used + skip + len + keep > self.size {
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
        debug_assert_eq!(self.reserved, 0, "a promise was neither placed nor taken back");
        self.reserved = 0;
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
    /// The memory as a handle several threads write through at once, each
    /// into the pieces the ring's allocator gave it (step 4's lanes, 2.8g).
    /// None: one thread only (the harvest then takes no lanes).
    ///
    /// # Safety
    /// The handle carries no lifetime: the caller must not use it after
    /// `self`'s memory goes, nor write through it a piece the allocator did
    /// not hand to the writing thread.
    unsafe fn shared(&mut self) -> Option<SharedRing> {
        None
    }
}

impl RingMemory for Vec<u8> {
    fn bytes(&mut self, at: u64, len: u64) -> &mut [u8] {
        &mut self[at as usize..(at + len) as usize]
    }
    unsafe fn shared(&mut self) -> Option<SharedRing> {
        Some(SharedRing { ptr: self.as_mut_ptr() as usize, len: self.len() as u64 })
    }
}

/// The ring's memory for several threads ([`RingMemory::shared`]): each
/// writes only pieces the ring's allocator handed to it, so no two threads
/// touch one byte.
#[derive(Clone, Copy)]
pub(crate) struct SharedRing {
    pub ptr: usize,
    pub len: u64,
}

impl SharedRing {
    /// # Safety
    /// `[at, at + len)` is a piece of the ring handed out to the caller's
    /// thread alone for this harvest, and the memory lives for the harvest.
    #[allow(clippy::mut_from_ref)] // (disjoint pieces by the allocator: see the safety rule)
    pub(crate) unsafe fn piece(&self, at: u64, len: u64) -> &mut [u8] {
        assert!(at.checked_add(len).is_some_and(|e| e <= self.len), "a piece outside the ring");
        // SAFETY: inside the ring; the piece is this thread's (above).
        unsafe { std::slice::from_raw_parts_mut((self.ptr + at as usize) as *mut u8, len as usize) }
    }
}

impl RingMemory for SharedRing {
    fn bytes(&mut self, at: u64, len: u64) -> &mut [u8] {
        // SAFETY: the harvest writes only pieces its allocator gave it, on
        // the thread that took them.
        unsafe { self.piece(at, len) }
    }
    unsafe fn shared(&mut self) -> Option<SharedRing> {
        Some(*self)
    }
}

/// The memory spine's state: the directory, physical pages, forced tiles,
/// card-written tiles. One per core (`super::spine`); tests make their own.
pub(crate) struct Spine {
    pub dir: Directory,
    pub physical: Watched<Physical>,
    /// Title tile addresses forced dirty (whole) → who forced them (bits of
    /// [`Src`]; instruments only).
    forced: Mutex<BTreeMap<u64, u32>>,
    /// Title tiles the card writes → the bytes last sent to the mirror
    /// (none yet: taken at the next harvest) and its undo log. In shards
    /// (2.8i, [`cards`]; one unless `VICTORY_CARD_SHARDS`), each tile's
    /// shard its lock: "the card lock" is the tile's shard.
    card: Cards,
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
    /// Whether short runs of card tiles travel as scatter records
    /// ([`set_scatter`](Self::set_scatter): the card side turns it on once
    /// its pass is made, `VICTORY_SCATTER`; off: every run is a copy).
    scatter: std::sync::atomic::AtomicBool,
    /// The slots of the compare's reference `R` (none: the compare is off,
    /// [`set_compare`](Self::set_compare)). Taken under the card lock or
    /// alone; nothing is waited for under it.
    refs: Mutex<Option<compare::Slots>>,
    /// The compare's cap rule (what the last compares found).
    caps: Mutex<compare::Caps>,
    /// Merge mode: per key of written ranges ([`compare::ranges_key`]), the blocks the last two
    /// finds of that key found (the next find's size; [`compare_set`](Self::compare_set)).
    found_by_key: Mutex<std::collections::HashMap<u64, (u32, u32)>>,
    /// Compare sets made so far: the turn of the next one's dispatch order.
    compare_turn: std::sync::atomic::AtomicU64,
    /// Whole sends that found the compare's reference full
    /// ([`compare_no_room`](Self::compare_no_room)).
    ref_full: std::sync::atomic::AtomicU64,
    /// The tiles the last harvest that compared looked at, and that
    /// harvest's epoch (count only: [`compared_tiles`](Self::compared_tiles)).
    compared: Mutex<(u64, Vec<u64>)>,
    /// The record buffers of the harvest (one harvest at a time; kept
    /// between harvests so that millions of records a second allocate
    /// nothing).
    scatter_bufs: Mutex<ScatterBufs>,
    /// Held to read by a harvest's reads of title memory, to write by a free
    /// (`title_memory_freeing`): nothing is freed under a read.
    pub freeing: RwLock<()>,
    /// Dirty parts found by pre-rounds since the last harvest
    /// ([`pre_watch`](Self::pre_watch)): the next harvest takes them as dirty.
    early: Mutex<Early>,
    /// Threads that work a harvest, the worker included
    /// (`VICTORY_HARVEST_THREADS`, [`set_threads`](Self::set_threads); 2.8g):
    /// 1, the harvest on the worker alone, as before; 2 and up, the
    /// subscribers beside step 4 ([`harvest_beside`](Self::harvest_beside));
    /// over 2, that many less two plain lanes in step 4 too.
    threads: std::sync::atomic::AtomicUsize,
    /// The helper threads ([`super::helpers`]).
    pub(crate) helpers: &'static super::helpers::Pool,
    /// The card lock's settings ([`card_lock`]; 2.8h), bits of
    /// [`card_lock::SMALL`] and its kin. 0: today's take points.
    card_lock: std::sync::atomic::AtomicU8,
    /// `Physical::sealed_elsewhere`'s count (P, 2.8k), read without the
    /// physical lock: 0, step 4 takes no physical lock at all.
    aliased_n: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// View pages sealed so far (only rises; `SEALED` is a net count): P's
    /// check that no seal is created during step 4.
    pub(crate) seals_created: std::sync::atomic::AtomicU64,
    /// The review's card candidates ([`levers::card_candidates`]): every card tile that may need a
    /// visit whatever the title wrote (a base tile with acks no list carries yet, a tile with no "last
    /// sent"), added with its shard held wherever a tile can come to that ([`Spine::soon`]); the scan
    /// looks at these instead of every card tile. A leaf lock: nothing is taken while it is held.
    visit_soon: Mutex<std::collections::HashSet<u64>>,
    /// The quiet chunks ([`quiet`], `VICTORY_QUIET=1`).
    pub(crate) quiet: quiet::Quiet,
    /// Merge mode ([`merge`]; [`set_merge`](Self::set_merge), `VICTORY_MERGE`): card tiles with a slot of
    /// the reference keep no "last sent"; the slot is their base.
    merge: std::sync::atomic::AtomicBool,
    /// Merge mode, counted: bytes landings left as the title's; blocks found again before their ack.
    pub(crate) merge_kept: std::sync::atomic::AtomicU64,
    pub(crate) merge_refound: std::sync::atomic::AtomicU64,
    /// Merge mode's audit ([`merge::Audit`], `VICTORY_MERGE_AUDIT`).
    audit: Mutex<merge::Audit>,
    /// What the next harvest looks at ([`super::scope`]; [`set_want`](Self::set_want)): taken by
    /// it, everything when none was set.
    want: Mutex<super::scope::Want>,
    /// The scope check ([`check`], `VICTORY_SCOPE_CHECK`).
    check: Mutex<check::Check>,
}

/// The card lock's settings (2.8h). The small fixes are on by default (the
/// PM, after run R2); with none set (`VICTORY_CARD_LOCK=0`) the spine takes
/// and lets go of its locks where it did before 2.8h.
pub(crate) mod card_lock {
    /// `VICTORY_CARD_LOCK` (default on; `0`: off): the small fixes at one lock (title faults
    /// look at a lock-free sealed bit first; the landing takes the card
    /// lock once a tile instead of once a compare block; the labels hold
    /// it over up to 64 tiles).
    pub(crate) const SMALL: u8 = 1;
    /// `VICTORY_CARD_SHARDS=N` (N > 1): the card lock in N shards (2.8i,
    /// [`super::cards`]; 16 by default, `1`: one lock).
    pub(crate) const SHARDS: u8 = 2;
    /// `VICTORY_SEALED_ONCE` (default on since 2.8k, the PM's decision after
    /// run R1; `0`: off, one physical take a tile as before): step 4's sealed
    /// check under one physical take a harvest (P).
    pub(crate) const SEALED_ONCE: u8 = 4;

    /// The settings from the environment.
    pub(crate) fn from_env() -> u8 {
        let var = |k: &str| std::env::var(k).ok();
        bits_of(var("VICTORY_CARD_LOCK").as_deref(), var("VICTORY_SEALED_ONCE").as_deref(), super::cards::from_env())
    }

    /// The settings from the variables' values and the card shards.
    pub(crate) fn bits_of(card_lock: Option<&str>, sealed_once: Option<&str>, shards: usize) -> u8 {
        let off = |v: Option<&str>| v.is_some_and(|v| v.trim() == "0");
        let mut bits = 0;
        if !off(card_lock) {
            bits |= SMALL;
        }
        if !off(sealed_once) {
            bits |= SEALED_ONCE;
        }
        if shards > 1 {
            bits |= SHARDS;
        }
        bits
    }

    #[cfg(test)]
    #[test]
    fn p_is_on_unless_the_setting_says_0() {
        assert_eq!(bits_of(None, None, 16), SMALL | SEALED_ONCE | SHARDS);
        assert_eq!(bits_of(None, Some("1"), 1), SMALL | SEALED_ONCE);
        assert_eq!(bits_of(None, Some("0"), 16), SMALL | SHARDS, "0: one take a tile, as before");
        assert_eq!(bits_of(Some("0"), Some("0"), 1), 0, "everything off: the take points before 2.8h");
    }
}

/// What pre-rounds found since the last harvest ([`Spine::pre_watch`]): the
/// write watch of these pages is **reset**, so nothing but this says they
/// were written. The next harvest takes both maps as dirty parts for
/// everything it does (the copies to the mirror, `Plan::runs` and
/// `Plan::parts` for every subscriber), exactly as if its own write watch
/// had found them.
#[derive(Default)]
struct Early {
    /// Tile → parts found and not (yet) taken by the pre-round's
    /// subscribers: the harvest hands them out as its own finds.
    unseen: BTreeMap<u64, u16>,
    /// Tile → parts the pre-round's subscribers took
    /// ([`Spine::early_seen`]): the harvest hands them out too, and names
    /// those nothing dirtied again in `Plan::seen`.
    seen: BTreeMap<u64, u16>,
}

impl Spine {
    pub fn new(capacity: u64) -> Spine {
        let physical = Physical::default();
        let aliased_n = physical.aliased_handle();
        Spine {
            dir: Directory::new(capacity),
            physical: Watched::new(At::Physical, physical),
            aliased_n,
            seals_created: std::sync::atomic::AtomicU64::new(0),
            visit_soon: Mutex::new(std::collections::HashSet::new()),
            quiet: quiet::Quiet::default(),
            merge: std::sync::atomic::AtomicBool::new(false),
            merge_kept: std::sync::atomic::AtomicU64::new(0),
            merge_refound: std::sync::atomic::AtomicU64::new(0),
            audit: Mutex::new(merge::Audit::default()),
            want: Mutex::new(super::scope::Want::All),
            check: Mutex::new(check::Check::default()),
            forced: Mutex::new(BTreeMap::new()),
            card: Cards::new(cards::from_env()),
            tracked: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(super::narrow::InFlight::default()),
            join_gaps: std::env::var("VICTORY_SYNC_JOIN").is_ok_and(|v| v == "1"),
            scatter: std::sync::atomic::AtomicBool::new(false),
            refs: Mutex::new(None),
            caps: Mutex::new(compare::Caps::new(compare::CAP_MAX)),
            found_by_key: Mutex::new(std::collections::HashMap::new()),
            compare_turn: std::sync::atomic::AtomicU64::new(0),
            ref_full: std::sync::atomic::AtomicU64::new(0),
            compared: Mutex::new((0, Vec::new())),
            scatter_bufs: Mutex::new(ScatterBufs::default()),
            landed_after: std::sync::atomic::AtomicU64::new(0),
            seq: std::sync::atomic::AtomicU64::new(0),
            freeing: RwLock::new(()),
            early: Mutex::new(Early::default()),
            threads: std::sync::atomic::AtomicUsize::new(super::helpers::threads_from_env()),
            helpers: Box::leak(Box::new(super::helpers::Pool::new())),
            card_lock: std::sync::atomic::AtomicU8::new(card_lock::from_env()),
        }
        .timing()
        .checking()
    }

    /// The scope check from the environment (`VICTORY_SCOPE_CHECK`).
    fn checking(self) -> Spine {
        self.set_scope_check(check::every_from_env());
        self
    }

    /// Lock waits are timed when a card-lock setting is on (2.8h, `held`),
    /// unless `VICTORY_LOCK_WAITS=0` (the settings without the timed path).
    fn timing(self) -> Spine {
        let off = std::env::var("VICTORY_LOCK_WAITS").is_ok_and(|v| v == "0");
        if self.card_lock() != 0 && !off {
            super::held::time_waits(true);
        }
        self
    }

    /// What the next harvest looks at ([`super::scope`]).
    pub(crate) fn set_want(&self, want: super::scope::Want) {
        *self.want.lock().unwrap_or_else(|e| e.into_inner()) = want;
    }

    /// The card lock's settings ([`card_lock`]), as bits.
    pub(crate) fn card_lock(&self) -> u8 {
        self.card_lock.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets the card lock's settings (tests; the core reads the environment).
    #[cfg(test)]
    pub(crate) fn set_card_lock(&self, bits: u8) {
        self.card_lock.store(bits, std::sync::atomic::Ordering::Relaxed);
        super::held::time_waits(bits != 0);
    }

    /// Whether the small fixes are on (`VICTORY_CARD_LOCK`, on by default).
    pub(crate) fn small_fixes(&self) -> bool {
        self.card_lock() & card_lock::SMALL != 0
    }

    /// The card lock's shards (`VICTORY_CARD_SHARDS`, 2.8i; 1: one lock).
    pub(crate) fn card_shards(&self) -> usize {
        self.card.n()
    }

    /// Puts the card tiles in `n` shards of `1 << shift` tiles a group
    /// (tests; nothing may use the spine meanwhile), with the bit.
    #[cfg(test)]
    pub(crate) fn set_card_shards(&self, n: usize, shift: u32) {
        self.card.reshard(n, shift);
        let bits = self.card_lock() & !card_lock::SHARDS | if n > 1 { card_lock::SHARDS } else { 0 };
        self.set_card_lock(bits);
    }

    /// Threads that work a harvest, the worker included ([`Spine::threads`]).
    pub fn threads(&self) -> usize {
        self.threads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets the threads of the harvests to come (tests, the harness).
    pub fn set_threads(&self, n: usize) {
        self.threads.store(n.clamp(1, super::helpers::SLOTS), std::sync::atomic::Ordering::Relaxed);
    }

    /// Turns the scatter pass's records on or off for the harvests to come
    /// (only on while whoever records the sync list can apply records).
    pub fn set_scatter(&self, on: bool) {
        self.scatter.store(on, std::sync::atomic::Ordering::Release);
    }

    /// Turns the card-side compare on for the harvests to come: `R` holds
    /// `bytes` bytes and the out buffer `cap_max` found blocks (only once
    /// whoever records the lists can make the second copies, write the slot
    /// tables and record the compare: `card::init`). Never turned off again:
    /// slots handed out stay with their tiles.
    pub fn set_compare(&self, bytes: u64, cap_max: u32) {
        *self.caps.lock().unwrap_or_else(|e| e.into_inner()) = compare::Caps::new(cap_max);
        let mut r = self.refs.lock().unwrap_or_else(|e| e.into_inner());
        if r.is_none() {
            *r = Some(compare::Slots::new(bytes));
        }
    }

    /// Turns merge mode on for the harvests to come ([`merge`]): only with the compare on
    /// ([`set_compare`](Self::set_compare)), and only once whoever records the lists can record the merge,
    /// the acks and the find (`card::init`). The card side never turns it off again (tiles that are base
    /// tiles keep no "last sent" to go back to).
    pub fn set_merge(&self, on: bool) {
        self.merge.store(on && self.compares(), std::sync::atomic::Ordering::Release);
    }

    /// Whether merge mode is on.
    pub fn merges(&self) -> bool {
        self.merge.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether the card-side compare is on.
    pub fn compares(&self) -> bool {
        self.refs.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Slots of `R` handed out, and how many it has (the log line).
    pub fn compare_slots(&self) -> Option<(u32, u32)> {
        self.refs.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|s| (s.used(), s.count()))
    }

    /// Whole sends of card tiles that found `R` full so far (each such tile
    /// has no slot and is read back whole; it asks again at its next whole
    /// send).
    pub fn compare_no_room(&self) -> u64 {
        self.ref_full.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A card tile's whole send found `R` full (`count` slots, all taken).
    /// Counted, and said loudly the first time: from here on every new card
    /// tile is read back whole, range by range, which is the cost the
    /// compare is there to remove (`rb_noref_bytes` counts the bytes; the
    /// `memory:` line shows the slots every 300 harvests).
    fn ref_full(&self, count: u32) {
        if self.ref_full.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
            tracing::error!(
                slots = count,
                mib = u64::from(count) * TILE >> 20,
                "mirror: THE COMPARE'S REFERENCE IS FULL: every slot is taken (slots are never given back), so card tiles first sent from now on have none and are READ BACK WHOLE at every harvest that names them (rb_noref_bytes counts it; VICTORY_REF_MB sets the size, at most 1024)"
            );
        }
    }

    /// Harvest `epoch` compares `set` (its list is recorded): the tiles it
    /// looks at, and how many of them the harvest numbered just below it
    /// compared too. Count only.
    pub fn compared_tiles(&self, epoch: u64, set: &compare::Set) -> (u64, u64) {
        // (Sorted and deduplicated, not a hashed set: the same two counts at a fraction of the cost.)
        let mut tiles = set.tiles.clone();
        tiles.sort_unstable();
        tiles.dedup();
        let mut last = self.compared.lock().unwrap_or_else(|e| e.into_inner());
        let again = if last.0 + 1 == epoch { sorted_common(&tiles, &last.1) } else { 0 };
        let n = tiles.len() as u64;
        *last = (epoch, tiles);
        (n, again)
    }

    /// The cap of a compare of `blocks` blocks ([`compare::Caps`]).
    pub fn compare_cap(&self, blocks: u64) -> u32 {
        self.caps.lock().unwrap_or_else(|e| e.into_inner()).cap(blocks)
    }

    /// A harvest's compare set for `pieces` (standing for `ranges`), with
    /// the cap rule's cap and the order turned once more than the set
    /// before it ([`compare::Set::rotated`]: no window is dispatched last
    /// every time).
    pub fn compare_set(&self, pieces: &[compare::Piece], ranges: Vec<(u64, u64)>) -> compare::Set {
        let turn = self.compare_turn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !self.merges() {
            return compare::Set::rotated(pieces, ranges, turn, |blocks| self.compare_cap(blocks));
        }
        // Merge mode: every tile with a ready slot is a base tile, and the compare is a find. Its out
        // buffer (what the list copies to staging) is sized by what the last two finds of the same
        // written ranges found (the same pieces hand the same ranges harvest after harvest); a key
        // not seen yet by what the last finds found on these tiles. A find over its size overflows
        // and its ranges are carried, as ever: the size moves card time, never what lands.
        let key = compare::ranges_key(&ranges);
        let known = self.found_by_key.lock().unwrap_or_else(|e| e.into_inner()).get(&key).map(|&(a, b)| u64::from(a.max(b)));
        let expect = known.unwrap_or_else(|| self.expected_found(pieces));
        let most = (self.caps.lock().unwrap_or_else(|e| e.into_inner()).max() / 2).max(compare::CAP_MIN);
        let mut set = compare::Set::rotated(pieces, ranges, turn, |blocks| self.caps.lock().unwrap_or_else(|e| e.into_inner()).cap_sized(blocks, expect, most));
        set.pairs = true;
        set.key = key;
        set.keyed = known.is_some();
        set
    }

    /// Merge mode: the find of `set` found `count` blocks (all of them, taken or not): the size of
    /// the next find of its key. (The map is emptied past 65,536 keys: a key then starts again
    /// from the tiles' counts.)
    pub fn found_for_key(&self, set: &compare::Set, count: u32) {
        if set.key == 0 {
            return;
        }
        let mut m = self.found_by_key.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() >= 1 << 16 && !m.contains_key(&set.key) {
            m.clear();
        }
        let e = m.entry(set.key).or_insert((count, count));
        *e = (e.1, count);
    }

    /// Merge mode: the blocks the last find over each tile of `pieces` found there (a tile once): the
    /// size of a find whose written ranges have no key yet ([`compare_set`](Self::compare_set)).
    ///
    /// shortcut: a tile's last count stands until a find finds blocks on it again, so a tile compared in
    /// several harvests for one in which the card wrote it is counted in each (the copy is larger than
    /// what is found, never smaller for it); a find sized by key after two finds of its key that found
    /// nothing is at the floor (64 blocks), so a burst there overflows; an overflowing find's ranges are
    /// carried as ever and land a harvest later (ledger: merge mode).
    fn expected_found(&self, pieces: &[compare::Piece]) -> u64 {
        let mut c = self.card.cursor(At::CompareSplit);
        let (mut sum, mut last) = (0u64, u64::MAX);
        for p in pieces {
            if p.tile != last {
                last = p.tile;
                sum += c.tile(p.tile).get(&p.tile).map_or(0, |ct| u64::from(ct.found_last));
            }
        }
        sum
    }

    /// A compare that found `count` blocks overflowed and its ranges are
    /// carried (`narrow::land_set`, after the carry): the next set's cap is
    /// at least `count` ([`compare::Caps::owes`]).
    pub fn compare_owes(&self, count: u32) {
        self.caps.lock().unwrap_or_else(|e| e.into_inner()).owes(count);
    }

    /// Tells the cap rule of a compare that found `count` blocks (tests
    /// that want a cap above the floor from the start).
    #[cfg(test)]
    pub(crate) fn compare_saw(&self, count: u32) {
        self.caps.lock().unwrap_or_else(|e| e.into_inner()).saw(count);
    }

    /// The sync list of harvest `epoch` is never sent (its harvest panicked
    /// or nobody took it). What that harvest changed in card tiles' "last
    /// sent" is for copies the mirror never got, so it is undone, as for a
    /// plan put back ([`put_back`](Self::put_back)), on every card tile the
    /// harvest visited (there is no plan to name them):
    /// - its runs are put back from the undo log and the tile is forced, so
    ///   the next harvest sends exactly those bytes again;
    /// - its **whole send** leaves the tile with no "last sent" again, and
    ///   its slot of the compare's reference not ready (the slot holds
    ///   nothing to compare against): the tile goes up whole at the next
    ///   harvest, by the normal path, and its slot is ready from the harvest
    ///   after that one. (Before: only the slot's readiness was dropped and
    ///   "last sent" kept, so the tile never went up whole again: its missed
    ///   send was never repeated and it was never compared again.)
    /// - where a later harvest visited the tile on top of this one (a
    ///   harvest nobody took for a long time), the log cannot be unwound in
    ///   order: "last sent" is dropped, and the tile goes up whole.
    pub fn sync_unsent(&self, epoch: u64) {
        self.check_unsent(epoch);
        let mut again = Vec::new();
        // (Shard by shard: what it does is per tile.)
        for i in 0..self.card.n() {
            let mut c = self.card.shard(i, At::PutBack);
            let visited: Vec<u64> = c
                .iter()
                // (Merge mode: a base tile this harvest or a later one visited. Which of them sent which
                // part is not kept, so every one is forced: its parts go up again, whole, and the merge
                // sends what differs. Review: `visited == epoch` alone missed a tile a later harvest
                // visited on top.)
                .filter(|(_, ct)| ct.place.filled_in(epoch) || ct.undo.iter().any(|u| u.epoch == epoch) || (ct.base && (ct.visited >= epoch || ct.acks.iter().any(|a| a.epoch == Some(epoch)))))
                .map(|(&t, _)| t)
                .collect();
            for &tile in &visited {
                undo_epoch(&mut c, tile, epoch);
                self.soon(tile);
                let Some(ct) = c.get_mut(&tile) else { continue };
                if ct.place.filled_in(epoch) || ct.undo.iter().any(|u| u.epoch == epoch) {
                    ct.sent = None;
                    ct.undo.clear();
                    ct.place.forget();
                }
                again.push(tile);
            }
            drop(c);
        }
        for tile in again {
            self.force(tile, TILE, Src::Abandon);
        }
    }

    /// What harvest `epoch`'s readback step does with written range
    /// `[at, at + len)`, tile by tile: the part on a card tile with a ready
    /// slot ([`TileRef::ready`]: its whole send rode an earlier harvest's
    /// sync list, and it still keeps "last sent") is compared on the card
    /// (`pieces`; `compared`: those parts as ranges, joined where they follow
    /// one another); every other part is read back whole as before
    /// (`whole`, joined likewise). With the compare off everything is
    /// `whole`, as one range.
    pub fn compare_split(&self, epoch: u64, at: u64, len: u64, whole: &mut Vec<(u64, u64)>, pieces: &mut Vec<compare::Piece>, compared: &mut Vec<(u64, u64)>) {
        let end = at.saturating_add(len);
        if !self.compares() {
            whole.push((at, end - at));
            return;
        }
        // (Joined only with a part this call added: ranges that merely touch
        // stay apart, they may lie in two regions.)
        let (w0, c0) = (whole.len(), compared.len());
        let join = |list: &mut Vec<(u64, u64)>, from: usize, a: u64, n: u64| {
            let fresh = list.len() > from;
            match list.last_mut() {
                Some(last) if fresh && last.0 + last.1 == a => last.1 += n,
                _ => list.push((a, n)),
            }
        };
        // (A walk over the range's shards; at one shard, one take.)
        let mut c = self.card.cursor(At::CompareSplit);
        let mut a = at;
        while a < end {
            let tile = a / TILE * TILE;
            let to = (tile + TILE).min(end);
            // (One look up a tile: merge mode's audit counts that a find is about to look at it.)
            let ready = c
                .tile(tile)
                .get_mut(&tile)
                .map(|ct| {
                    ct.moved += 1;
                    &*ct
                })
                .filter(|ct| ct.sent.is_some() || ct.base)
                .and_then(|ct| ct.place.ready(epoch))
                .and_then(|slot| self.bound_mirror(tile).map(|m| (slot, m)));
            match ready {
                Some((slot, mirror)) => {
                    pieces.push(compare::Piece { tile, mirror, slot, from: (a - tile) as u32, to: (to - tile) as u32 });
                    join(compared, c0, a, to - a);
                }
                None => join(whole, w0, a, to - a),
            }
            a = to;
        }
    }

    /// The landing of a compare's out buffer `out` ([`compare::decode`]):
    /// every block the card found different is landed **whole**, as a
    /// written entry's bytes are ([`land_traced`](Self::land_traced), with
    /// the harvest's `after`): the bytes that differ from "last sent" as it
    /// was then, and that no later harvest sent, are stored. The compare
    /// took the whole block into `R`, so the whole block is offered here
    /// (`compare`'s first departure). The cap rule is told what was found.
    /// `Err`: the buffer cannot be read (nothing landed).
    pub fn land_compared(&self, set: &compare::Set, out: &[u8], after: u64, store: impl FnMut(u64, &[u8], bool)) -> Result<Compared, String> {
        self.land_compared_with(set, out, after, store)
    }

    /// [`land_compared`](Self::land_compared) into any [`Store`] (the readback's batches the runs of a block).
    pub fn land_compared_with(&self, set: &compare::Set, out: &[u8], after: u64, mut store: impl Store) -> Result<Compared, String> {
        let mut landing = Landing::default();
        // (One clock pair per set, not per block: 2.8h.)
        let held = std::time::Instant::now();
        let mut blocks = 0u64;
        let decoded = if self.small_fixes() || set.pairs {
            // 2.8h A2: the blocks grouped by tile, each tile landed under one
            // take of the card lock. (A find's pairs always: `merge::land`.)
            let mut found: Vec<(u64, &[u8])> = Vec::new();
            // (2.8l, `VICTORY_LAND_SPLIT=1`) The decode, before any take: `land_decode_ms`
            // (its sort and tile spans are added in `land_blocks`).
            let t = landsplit::on().then(std::time::Instant::now);
            let d = compare::decode(set, out, |address, bytes| found.push((address, bytes)));
            if let Some(t) = t {
                crate::budget::add_since(crate::budget::Counter::LandDecodeNs, t);
            }
            blocks = found.len() as u64;
            landing = self.land_blocks(&mut found, after, &mut store);
            d
        } else {
            compare::decode(set, out, |address, bytes| {
                let l = self.land_untimed(Landed::Written, address, bytes, after, &mut store);
                blocks += 1;
                landing.stored += l.stored;
                landing.no_sent += l.no_sent;
                landing.whole_undo += l.whole_undo;
            })
        };
        crate::budget::add_since(crate::budget::Counter::LandCardHoldNs, held);
        crate::budget::add(crate::budget::Counter::LandBlocks, blocks);
        let decoded = decoded?;
        self.caps.lock().unwrap_or_else(|e| e.into_inner()).saw(decoded.count);
        self.found_for_key(set, decoded.count);
        Ok(Compared { decoded, landing })
    }

    pub fn physical(&self) -> Held<'_, Physical> {
        self.physical_at(At::Notify)
    }

    /// [`physical`](Self::physical), taken at `at` (said by the watch while it is held).
    pub(crate) fn physical_at(&self, at: At) -> Held<'_, Physical> {
        self.physical.lock(at)
    }

    /// Who holds the card lock and the physical lock, and how many wait for
    /// each (the watch; no lock taken).
    pub(crate) fn lock_states(&self) -> [super::held::LockState; 2] {
        [self.card.state(), self.physical.state()]
    }

    /// The card lock (its longest-held shard, named when there are several)
    /// and the physical lock in words (the stall line; no lock taken).
    pub(crate) fn locks_shown(&self) -> [String; 2] {
        [self.card.shown(), self.physical.state().shown()]
    }

    /// Whether this thread holds a card shard or the physical lock (the
    /// fault handler, fetches: such a thread must not take them again).
    /// (2.8i: the shards by this thread's own count, no lock looked at.)
    pub(crate) fn held_by_this_thread(&self) -> bool {
        self.card.held_by_me() || self.physical.held_by(super::held::thread())
    }

    /// Whether this thread holds a card shard (2.8h: a fault of the
    /// landing thread under it is counted).
    pub(crate) fn card_held_by_this_thread(&self) -> bool {
        self.card.held_by_me()
    }

    /// Whether the spine's other locks are taken right now, by name (a look
    /// by the watch; nothing waits).
    pub(crate) fn busy_locks(&self) -> Vec<(&'static str, bool)> {
        use super::held::busy;
        vec![
            ("forced", busy(&self.forced)),
            ("in_flight", busy(&self.in_flight)),
            ("tracked", busy(&self.tracked)),
            ("scatter_bufs", busy(&self.scatter_bufs)),
            ("refs", busy(&self.refs)),
            ("caps", busy(&self.caps)),
            ("freeing(write)", matches!(self.freeing.try_read(), Err(std::sync::TryLockError::WouldBlock))),
        ]
    }

    /// Runs `f` with the card lock and the physical lock held (tests of the
    /// watch: a holder that does not come back).
    #[cfg(test)]
    pub(crate) fn with_card_and_physical_held<R>(&self, f: impl FnOnce() -> R) -> R {
        let _card = self.card.shard(0, At::Test);
        let _physical = self.physical.lock(At::Test);
        f()
    }

    /// Card tiles, if the card lock is free now (the watch's gauge: it never
    /// waits for a lock a stalled harvest or landing holds).
    pub fn card_tiles_now(&self) -> Option<usize> {
        self.card.len_now(At::Gauges)
    }

    /// Whether the card lock or the physical lock has been held by one
    /// taker for over `ms`.
    pub(crate) fn held_over(&self, ms: u64) -> bool {
        self.card.held_over(ms) || self.physical.held_over(ms)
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
        let mut c = self.card.cursor(At::Declare);
        for tile in at / TILE..at.saturating_add(len).div_ceil(TILE) {
            if let std::collections::hash_map::Entry::Vacant(v) = c.tile(tile * TILE).entry(tile * TILE) {
                v.insert(CardTile::default());
                self.soon(tile * TILE);
            }
        }
    }

    /// Whether title tile `tile` is forced dirty (tests).
    #[cfg(test)]
    pub fn is_forced(&self, tile: u64) -> bool {
        self.forced.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&(tile / TILE * TILE))
    }

    /// Whether title tile `tile` has a write in flight (tests).
    #[cfg(test)]
    pub fn is_in_flight(&self, tile: u64) -> bool {
        self.in_flight.lock().unwrap_or_else(|e| e.into_inner()).has(tile)
    }

    /// The "last sent" of card tile `tile`, if it keeps one (tests).
    #[cfg(test)]
    pub fn last_sent(&self, tile: u64) -> Option<Vec<u8>> {
        self.card.lock(tile, At::Test).get(&tile).and_then(|t| t.sent.as_ref().map(|s| s.to_vec()))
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
        let (first, last) = (at / TILE, at.saturating_add(len).div_ceil(TILE));
        // (Shard by shard over the shards the range meets; at one shard,
        // one take, as before.)
        for i in self.card.shards_of(first, last) {
            let c = self.card.shard(i, At::Declare);
            if c.is_empty() {
                continue;
            }
            if self.card.tiles_in(i, first, last).any(|tile| c.contains_key(&(tile * TILE))) {
                return true;
            }
        }
        false
    }

    /// Title memory `[at, at + len)` shows something else, or nothing: the
    /// "last sent" of its tiles goes (taken again at the next harvest, after
    /// the tile goes up whole).
    pub fn forget_sent(&self, at: u64, len: u64, why: Src) {
        let (first, last) = (at / TILE, at.saturating_add(len).div_ceil(TILE));
        // The memory is gone or shows other pages (the callers that matter
        // fetched a sealed tile first); any other reason leaves a sealed
        // tile as it is: nothing of the title's is there to send, the mirror
        // holds everything (2.8d).
        let gone = matches!(why, Src::Freed | Src::Remapped | Src::Unmapping);
        // (Counted: tiles that had a "last sent" to drop.)
        let mut dropped = 0u64;
        // Shard by shard over the shards the range meets (at one shard, one
        // take, as before): the shard's tiles or the range's, the fewer.
        for i in self.card.shards_of(first, last) {
            let mut c = self.card.shard(i, At::Forget);
            if c.is_empty() {
                continue;
            }
            if self.card.count_in(i, first, last) > c.len() as u64 {
                for (t, s) in c.iter_mut() {
                    if (first..last).contains(&(t / TILE)) {
                        dropped += u64::from(forget_tile(&self.dir, s, gone));
                        self.soon(*t);
                    }
                }
            } else {
                for tile in self.card.tiles_in(i, first, last) {
                    if let Some(s) = c.get_mut(&(tile * TILE)) {
                        dropped += u64::from(forget_tile(&self.dir, s, gone));
                        self.soon(tile * TILE);
                    }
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
    ///
    /// It destroys every card result on the tiles that has not landed, and
    /// sends 64 KiB a tile: only for results that are **gone or unknowable**
    /// (a list that never ran or whose recorder died, an abandoned harvest,
    /// a range no longer mirrored as one piece; each caller says why). A
    /// readback that only finds no room now is carried to the next harvest
    /// (`narrow::read_back`), never resent: at the house that fed on itself
    /// (0.7-0.8 GB a second refused, ~11,000 tiles a second sent whole, their
    /// card results overwritten with stale title bytes; run s28b-r4-scatter).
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
    /// be card-written, or not taken yet), a written entry stores nothing
    /// and a copy destination everything (below). Returns what was stored
    /// and what was not ([`Landing`]).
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
    /// skipped.
    ///
    /// **A written entry never stores whole** (2.8b, after run r4: a landing
    /// stored a whole 185 MiB region from a mirror snapshot at least a batch
    /// old over live title memory, and the title crashed on its own data).
    /// shortcut: where its tile keeps no "last sent" (never told
    /// card-written, the first whole send still pending, forgotten, put
    /// back), or a later harvest sent the tile whole (a remap, a resend),
    /// there is nothing to tell the card's bytes from stale ones: **nothing
    /// is stored** for that tile, the bytes are counted ([`Landing`]:
    /// `no_sent`, `whole_undo`) and the card's results there are lost. Title
    /// memory stays the truth; the tile goes up whole from it (or just did),
    /// which is what `resend` says of such tiles.
    ///
    /// A **copy destination** ([`Landed::CopyDest`]: the result of a title
    /// copy into memory no mirrored buffer covers, which exists nowhere but
    /// in these bytes) is stored whole in those cases, as before: its range
    /// is the copy's own destination, which the copy overwrites anyway.
    pub fn land_as(&self, kind: Landed, at: u64, bytes: &[u8], after: u64, mut store: impl FnMut(u64, &[u8])) -> Landing {
        self.land_traced(kind, at, bytes, after, |a, b, _| store(a, b))
    }

    /// [`land_as`](Self::land_as); `store` is also told whether the chunk is
    /// stored whole (else: only what differed from "last sent").
    pub fn land_traced(&self, kind: Landed, at: u64, bytes: &[u8], after: u64, store: impl FnMut(u64, &[u8], bool)) -> Landing {
        self.land_traced_with(kind, at, bytes, after, store)
    }

    /// [`land_traced`](Self::land_traced) with any [`Store`] (C10: one that
    /// counts what it stores over).
    pub(crate) fn land_traced_with(&self, kind: Landed, at: u64, bytes: &[u8], after: u64, mut store: impl Store) -> Landing {
        // The card lock over the whole range. (2.8g run g2 took it a tile at a
        // time: under Wine every tile became a contended hand-off with the
        // harvest, the landing thread took twice its time, and the frame,
        // which waits on landings, went from 53 to 80 ms.) Its hold is on the
        // budget line, `land_card_hold_ms`: timed here once per item (a
        // whole entry), and per compare set in `land_compared` (2.8h: no
        // longer two clock reads per compare block).
        let held = std::time::Instant::now();
        let out = self.land_untimed(kind, at, bytes, after, &mut store);
        crate::budget::add_since(crate::budget::Counter::LandCardHoldNs, held);
        out
    }

    /// [`land_traced`](Self::land_traced) with no clock read: one take of
    /// the card lock over the range. With shards (2.8i) the range's tiles
    /// are walked **descending**, one shard held at a time (let go when the
    /// walk leaves it): step 4 walks ascending, so the two do not move
    /// through the shards in lockstep. Exact: a landing is per tile (its
    /// "last sent", its undo log, its stores), and the tiles of one range do
    /// not overlap.
    fn land_untimed(&self, kind: Landed, at: u64, bytes: &[u8], after: u64, store: &mut impl Store) -> Landing {
        self.landed_after.fetch_max(after, std::sync::atomic::Ordering::AcqRel);
        if self.card.n() == 1 {
            let mut c = self.card.shard(0, At::Land);
            crate::budget::add(crate::budget::Counter::LandTakes, 1);
            let out = self.land_held(&mut c, kind, at, bytes, after, store);
            drop(c);
            return out;
        }
        let mut out = Landing::default();
        let end = at + bytes.len() as u64;
        if end == at {
            return out;
        }
        let mut cur = self.card.cursor(At::Land);
        let mut tile = (end - 1) / TILE * TILE;
        loop {
            let (a, to) = (tile.max(at), (tile + TILE).min(end));
            let now = &bytes[(a - at) as usize..(to - at) as usize];
            self.land_piece(cur.tile(tile), kind, a, now, after, store, &mut out);
            if tile <= at {
                break;
            }
            tile -= TILE;
        }
        crate::budget::add(crate::budget::Counter::LandTakes, cur.takes);
        out
    }

    /// A compare set's blocks (written entries, as `compare::decode` found
    /// them) landed tile by tile, one take of the card lock a tile
    /// (2.8h A2; before: one a block, ~40k a frame at the house).
    ///
    /// Exact: what a landing does to a tile is per tile (its "last sent",
    /// its undo log, the stores of its bytes), and blocks of one tile do not
    /// overlap, so landing a tile's blocks under one take is the order
    /// today's per-block takes allow when nothing comes between them.
    /// Blocks of one tile keep their order among themselves (a stable sort).
    /// A tile named twice for one block (decode does not refuse it) lands
    /// block by block, in decode order, as before. Two mirror tiles showing
    /// one view page land in the card's thread order today, so any order of
    /// tiles is valid.
    fn land_blocks(&self, found: &mut [(u64, &[u8])], after: u64, store: &mut impl Store) -> Landing {
        // 2.8l o (`VICTORY_LAND_OPEN`, on unless 0): what a write fault would do for the tile, before the take.
        #[cfg(windows)]
        let mut opener = |tile: u64| self.open_tile(tile, &mut super::protect());
        #[cfg(windows)]
        let open: Option<&mut dyn FnMut(u64) -> bool> = if slim::open_on() { Some(&mut opener) } else { None };
        #[cfg(not(windows))]
        let open: Option<&mut dyn FnMut(u64) -> bool> = None;
        self.land_blocks_with(found, after, store, open)
    }

    /// [`land_blocks`](Self::land_blocks), with the pre-open `open` (called for a tile with no shard held;
    /// whether it opened anything).
    fn land_blocks_with(&self, found: &mut [(u64, &[u8])], after: u64, store: &mut impl Store, mut open: Option<&mut dyn FnMut(u64) -> bool>) -> Landing {
        let mut out = Landing::default();
        self.landed_after.fetch_max(after, std::sync::atomic::Ordering::AcqRel);
        let sorting = landsplit::on().then(std::time::Instant::now);
        found.sort_by_key(|&(a, _)| a);
        let mut scratch = LandScratch::default();
        // The tiles' spans of `found`; with shards (2.8i) landed descending
        // (step 4 walks ascending: no lockstep through the shards), still
        // one take a tile.
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut i = 0;
        while i < found.len() {
            let tile = found[i].0 / TILE * TILE;
            let mut j = i + 1;
            while j < found.len() && found[j].0 / TILE * TILE == tile {
                j += 1;
            }
            spans.push((i, j));
            i = j;
        }
        if self.card.n() > 1 {
            spans.reverse();
        }
        if let Some(t) = sorting {
            crate::budget::add_since(crate::budget::Counter::LandDecodeNs, t);
        }
        for (i, j) in spans {
            let tile = found[i].0 / TILE * TILE;
            let blocks = &found[i..j];
            let twice = blocks.windows(2).any(|w| w[0].0 + compare::BLOCK > w[1].0);
            let pairs = blocks[0].1.len() as u64 == compare::PAIR;
            let open_started = std::time::Instant::now();
            let opened = match open.as_mut() {
                Some(f) if self.dir.mirror_of(tile).is_some() => f(tile),
                _ => false,
            };
            crate::budget::add_since(crate::budget::Counter::RvLandOpenNs, open_started);
            if opened {
                crate::budget::add(crate::budget::Counter::LandOpen, 1);
            }
            let mut c = self.card.lock(tile, At::Land);
            crate::budget::add(crate::budget::Counter::LandTakes, 1);
            let tile_started = std::time::Instant::now();
            let l = if twice {
                let mut l = Landing::default();
                for blk in blocks {
                    // (A find's pairs: block by block through the base landing.)
                    let k = if pairs { self.land_tile(&mut c, tile, std::slice::from_ref(blk), after, store, &mut scratch) } else { self.land_held(&mut c, Landed::Written, blk.0, blk.1, after, store) };
                    l.stored += k.stored;
                    l.no_sent += k.no_sent;
                    l.whole_undo += k.whole_undo;
                }
                l
            } else {
                self.land_tile(&mut c, tile, blocks, after, store, &mut scratch)
            };
            crate::budget::add_since(crate::budget::Counter::RvLandTileNs, tile_started);
            drop(c);
            // Merge mode: what the base landing asks for once the shard is let go.
            let did = std::mem::take(&mut scratch.did);
            if did.unread {
                // resend: title memory of a found block cannot be read, so whether the title stored there
                // is not known: whole, from title memory (its base filled again).
                self.resend(tile, TILE, Src::MergeUnread);
            } else if did.force {
                // The title's bytes stayed over a card result: the tile goes up again.
                self.force(tile, TILE, Src::MergeKept);
            }
            if did.kept != 0 {
                self.merge_kept.fetch_add(did.kept, std::sync::atomic::Ordering::Relaxed);
                crate::budget::add(crate::budget::Counter::MergeKeptBytes, did.kept);
            }
            if did.refound != 0 {
                self.merge_refound.fetch_add(did.refound, std::sync::atomic::Ordering::Relaxed);
                crate::budget::add(crate::budget::Counter::MergeRefound, did.refound);
            }
            if opened && l.stored == 0 {
                crate::budget::add(crate::budget::Counter::LandOpenUnused, 1);
            }
            out.stored += l.stored;
            out.no_sent += l.no_sent;
            out.whole_undo += l.whole_undo;
        }
        out
    }

    /// 2.8l o: what a write fault in the tile's page does ([`Physical::write_fault`]: every address that shows
    /// it opened, the page dirty), done by [`Physical::written`] before the landing's store, with the physical
    /// lock alone (no shard held: the order shard, physical is not touched). A sealed page is left alone (a
    /// landing stores nothing there). Whether it was asked.
    pub(crate) fn open_tile(&self, tile: u64, os: &mut impl Protect) -> bool {
        let mut p = self.physical_at(At::Land);
        if p.sealed_tile_at(tile as usize).is_some() {
            return false;
        }
        p.written(tile as usize, TILE as usize, os);
        true
    }

    /// The written blocks `blocks` of card tile `tile` (addresses rising,
    /// not overlapping, all in the tile), card lock held: what
    /// [`land_held`](Self::land_held) does for each in turn, with one
    /// `undo.retain` and one replay of the undo log over their span.
    fn land_tile(
        &self,
        c: &mut HashMap<u64, CardTile>,
        tile: u64,
        blocks: &[(u64, &[u8])],
        after: u64,
        store: &mut impl Store,
        scratch: &mut LandScratch,
    ) -> Landing {
        self.land_tile_mode(c, tile, blocks, after, store, scratch, slim::slim())
    }

    /// [`land_tile`](Self::land_tile), the slim path (2.8l, [`slim`]) or today's.
    #[allow(clippy::too_many_arguments)]
    fn land_tile_mode(
        &self,
        c: &mut HashMap<u64, CardTile>,
        tile: u64,
        blocks: &[(u64, &[u8])],
        after: u64,
        store: &mut impl Store,
        scratch: &mut LandScratch,
        slim: bool,
    ) -> Landing {
        let mut out = Landing::default();
        let total: u64 = blocks.iter().map(|b| b.1.len() as u64).sum();
        if blocks.is_empty() || self.dir.mirror_of(tile).is_none() {
            return out;
        }
        match c.get(&tile) {
            Some(ct) if ct.label == Label::Sealed => {
                instr::add(instr::N::LandSkipSealedBytes, total);
                return out;
            }
            Some(ct) if after < ct.fetched => {
                instr::add(instr::N::LandSkipFetchedBytes, total);
                return out;
            }
            _ => {}
        }
        let pairs = blocks[0].1.len() as u64 == compare::PAIR;
        // (The audit: a landing looked at the tile.)
        if let Some(ct) = c.get_mut(&tile) {
            ct.moved += 1;
        }
        if let Some(ct) = c.get_mut(&tile).filter(|ct| ct.base || pairs) {
            // Merge mode: a find's pairs land on the base tile they were found on.
            let found = blocks.len() as u64 * compare::BLOCK;
            if !ct.base || !pairs {
                // The tile lost its base since the find (forgotten: it goes up whole), or a block that is
                // no pair: nothing to tell the card's bytes by.
                out.no_sent += found;
                return out;
            }
            if ct.place.ready(after + 1).is_none() {
                // Its base was filled by a harvest the find did not see (a whole send since).
                out.whole_undo += found;
                return out;
            }
            ct.moved += 1;
            ct.found_last = blocks.len().min(usize::from(u16::MAX)) as u16;
            let did = merge::land(tile, ct, blocks, after, store, &mut scratch.merge, &mut out);
            // (Its acks wait for the tile's next visit.)
            self.soon(tile);
            crate::budget::add(crate::budget::Counter::LandStoreRuns, did.runs);
            crate::budget::add(crate::budget::Counter::LandStoreCalls, did.calls);
            scratch.did.kept += did.kept;
            scratch.did.refound += did.refound;
            scratch.did.force |= did.force;
            scratch.did.unread |= did.unread;
            return out;
        }
        if pairs {
            out.no_sent += blocks.len() as u64 * compare::BLOCK;
            return out;
        }
        let Some(CardTile { sent: Some(sent), undo, .. }) = c.get_mut(&tile) else {
            out.no_sent += total;
            return out;
        };
        let mut clk = landsplit::Clock::new();
        undo.retain(|u| u.epoch > after);
        if undo.iter().any(|u| u.whole) {
            out.whole_undo += total;
            return out;
        }
        if slim {
            let (runs, calls) = slim::land(tile, sent, 0, undo, blocks, store, &mut scratch.slim, &mut out);
            clk.span = (blocks[blocks.len() - 1].0 - blocks[0].0) as u64 + blocks[blocks.len() - 1].1.len() as u64;
            clk.lap(landsplit::STORE); // the slim take as a whole (retain, replay, diff, stores)
            clk.finish();
            crate::budget::add(crate::budget::Counter::LandStoreRuns, runs);
            crate::budget::add(crate::budget::Counter::LandStoreCalls, calls);
            return out;
        }
        let mut runs = 0u64;
        let lo = (blocks[0].0 - tile) as usize;
        let hi = (blocks[blocks.len() - 1].0 - tile) as usize + blocks[blocks.len() - 1].1.len();
        // "Last sent" over the span when the batch ran, and which bytes later harvests sent.
        let (then, later) = (&mut scratch.then, &mut scratch.later);
        then.clear();
        then.extend_from_slice(&sent[lo..hi]);
        later.clear();
        later.resize(hi - lo, false);
        for u in undo.iter().rev() {
            for (f, old) in u.runs() {
                if clk.on() {
                    clk.runs += 1;
                }
                let t = f + old.len();
                let (f2, t2) = (f.max(lo), t.min(hi));
                if f2 < t2 {
                    then[f2 - lo..t2 - lo].copy_from_slice(&old[f2 - f..t2 - f]);
                    later[f2 - lo..t2 - lo].fill(true);
                }
            }
        }
        clk.span = (hi - lo) as u64;
        clk.lap(landsplit::PREP);
        for &(a, now) in blocks {
            let off = (a - tile) as usize;
            let (x0, len) = (off - lo, now.len());
            let (then, later) = (&then[x0..x0 + len], &later[x0..x0 + len]);
            let found = differing(now, then);
            clk.lap(landsplit::DIFF);
            for (x, y) in found {
                let mut i = x;
                while i < y {
                    if later[i] {
                        i += 1;
                        continue;
                    }
                    let j = (i..y).find(|&k| later[k]).unwrap_or(y);
                    store.over(a + i as u64, &then[i..j]);
                    store.run(a + i as u64, &now[i..j], false);
                    sent[off + i..off + j].copy_from_slice(&now[i..j]);
                    out.stored += (j - i) as u64;
                    runs += 1;
                    i = j;
                }
            }
            clk.lap(landsplit::STORE);
        }
        clk.finish();
        crate::budget::add(crate::budget::Counter::LandStoreRuns, runs);
        crate::budget::add(crate::budget::Counter::LandStoreCalls, runs);
        out
    }

    /// The body of a landing over `[at, at + bytes.len())`, card lock held
    /// (`c`): tile by tile, as [`land_as`](Self::land_as) says.
    fn land_held(&self, c: &mut CardMap, kind: Landed, at: u64, bytes: &[u8], after: u64, store: &mut impl Store) -> Landing {
        let mut out = Landing::default();
        let end = at + bytes.len() as u64;
        let mut a = at;
        while a < end {
            let tile = a / TILE * TILE;
            let to = (tile + TILE).min(end);
            let now = &bytes[(a - at) as usize..(to - at) as usize];
            self.land_piece(c, kind, a, now, after, store, &mut out);
            a = to;
        }
        out
    }

    /// One tile's piece of a landing, `now` at `a` (within one tile), its
    /// shard held (`c`): what [`land_as`](Self::land_as) says of a tile.
    #[allow(clippy::too_many_arguments)]
    fn land_piece(&self, c: &mut CardMap, kind: Landed, a: u64, now: &[u8], after: u64, store: &mut impl Store, out: &mut Landing) {
        self.land_piece_mode(c, kind, a, now, after, store, out, slim::slim())
    }

    /// [`land_piece`](Self::land_piece), the slim path (2.8l, [`slim`]) or today's.
    #[allow(clippy::too_many_arguments)]
    fn land_piece_mode(&self, c: &mut CardMap, kind: Landed, a: u64, now: &[u8], after: u64, store: &mut impl Store, out: &mut Landing, slim: bool) {
        let tile = a / TILE * TILE;
        let (off, len) = ((a - tile) as usize, now.len());
        // (Under the lock, as before 2.8g: a free's `forget_sent` holds it
        // while it takes the tile's "last sent", before the address can go.)
        if self.dir.mirror_of(tile).is_none() {
            return;
        }
        match c.get(&tile) {
            Some(ct) if ct.label == Label::Sealed => {
                // The mirror holds it; the title has not touched it.
                instr::add(instr::N::LandSkipSealedBytes, len as u64);
                return;
            }
            Some(ct) if after < ct.fetched => {
                // A fetch after this readback's harvest was sent brought it.
                instr::add(instr::N::LandSkipFetchedBytes, len as u64);
                return;
            }
            _ => {}
        }
        // (The audit: a landing looked at the tile.)
        if let Some(ct) = c.get_mut(&tile) {
            ct.moved += 1;
        }
        if c.get(&tile).is_some_and(|ct| ct.base) {
            // Merge mode: a whole entry on a base tile (its slot was not ready for the harvest that read
            // it back: filled by that harvest's own list; or a copy destination that came under a card
            // tile). There is no "last sent" to tell the card's bytes by: a written entry stores nothing
            // (its card results are lost, as with a whole send since on today's path: the fill sent title
            // memory over them), a copy destination everything (title memory then differs from the base
            // and goes up).
            match kind {
                Landed::Written => out.no_sent += len as u64,
                Landed::CopyDest => {
                    store.run(a, now, true);
                    crate::budget::add(crate::budget::Counter::LandStoreRuns, 1);
                    crate::budget::add(crate::budget::Counter::LandStoreCalls, 1);
                    out.stored += len as u64;
                }
            }
            return;
        }
        match c.get_mut(&tile) {
            Some(CardTile { sent: Some(sent), undo, .. }) => {
                let mut clk = landsplit::Clock::new();
                undo.retain(|u| u.epoch > after);
                let sent = &mut sent[off..off + len];
                if undo.iter().any(|u| u.whole) {
                    match kind {
                        Landed::Written => out.whole_undo += len as u64,
                        Landed::CopyDest => {
                            store.run(a, now, true);
                crate::budget::add(crate::budget::Counter::LandStoreRuns, 1);
                crate::budget::add(crate::budget::Counter::LandStoreCalls, 1);
                            out.stored += len as u64;
                        }
                    }
                    return;
                }
                if slim {
                    thread_local! {
                        static PIECE: std::cell::RefCell<LandScratch> = std::cell::RefCell::new(LandScratch::default());
                    }
                    let (runs, calls) = PIECE.with(|s| slim::land(tile, sent, off, undo, &[(a, now)], store, &mut s.borrow_mut().slim, out));
                    clk.span = len as u64;
                    clk.lap(landsplit::STORE); // the slim take as a whole
                    clk.finish();
                    crate::budget::add(crate::budget::Counter::LandStoreRuns, runs);
                    crate::budget::add(crate::budget::Counter::LandStoreCalls, calls);
                    return;
                }
                let mut runs = 0u64;
                // "Last sent" when the batch ran, and which bytes later harvests sent.
                let mut then = sent.to_vec();
                let mut later = vec![false; len];
                for u in undo.iter().rev() {
                    // (A visit's runs do not overlap: their order within it does not matter.)
                    for (f, old) in u.runs() {
                        if clk.on() {
                            clk.runs += 1;
                        }
                        let t = f + old.len();
                        let (f2, t2) = (f.max(off), t.min(off + len));
                        if f2 < t2 {
                            then[f2 - off..t2 - off].copy_from_slice(&old[f2 - f..t2 - f]);
                            later[f2 - off..t2 - off].fill(true);
                        }
                    }
                }
                clk.span = len as u64;
                clk.lap(landsplit::PREP);
                let found = differing(now, &then);
                clk.lap(landsplit::DIFF);
                for (x, y) in found {
                    let mut i = x;
                    while i < y {
                        if later[i] {
                            i += 1;
                            continue;
                        }
                        let j = (i..y).find(|&k| later[k]).unwrap_or(y);
                        store.over(a + i as u64, &then[i..j]);
                        store.run(a + i as u64, &now[i..j], false);
                        sent[i..j].copy_from_slice(&now[i..j]);
                        out.stored += (j - i) as u64;
                        runs += 1;
                        i = j;
                    }
                }
                clk.lap(landsplit::STORE);
                clk.finish();
                crate::budget::add(crate::budget::Counter::LandStoreRuns, runs);
                crate::budget::add(crate::budget::Counter::LandStoreCalls, runs);
            }
            _ => match kind {
                Landed::Written => out.no_sent += len as u64,
                Landed::CopyDest => {
                    store.run(a, now, true);
                crate::budget::add(crate::budget::Counter::LandStoreRuns, 1);
                crate::budget::add(crate::budget::Counter::LandStoreCalls, 1);
                    out.stored += len as u64;
                }
            },
        }
    }

    /// [`land_as`](Self::land_as) for a written entry: the bytes stored.
    pub fn land(&self, at: u64, bytes: &[u8], after: u64, store: impl FnMut(u64, &[u8])) -> u64 {
        self.land_as(Landed::Written, at, bytes, after, store).stored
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
    /// Makes the chunks step 1 found clean long enough quiet ([`quiet`]): a chunk inside one watched region,
    /// holding no card tile (a seal of a private tile is a protection of its own), that the platform can make
    /// read-only with nothing unharvested in it.
    fn quiet_make_due(&self, os: &mut impl Os) {
        let started = std::time::Instant::now();
        for c in self.quiet.take_due() {
            let (at, end) = (c * quiet::CHUNK, (c + 1) * quiet::CHUNK);
            let one_region = self.dir.live_in(at, end).iter().filter(|r| r.kind == RegionKind::Watched).any(|r| r.start <= at && r.end() >= end);
            let card_tile = (at / TILE..end / TILE).any(|t| self.card.lock(t * TILE, At::HarvestScan).contains_key(&(t * TILE)));
            if !one_region || card_tile {
                crate::budget::add(crate::budget::Counter::RvQuietRefused, 1);
                continue;
            }
            if self.quiet.make(c, |a, l| os.quiet_private(a as usize, l as usize)) {
                crate::budget::add(crate::budget::Counter::RvQuietMade, 1);
            } else {
                crate::budget::add(crate::budget::Counter::RvQuietRefused, 1);
            }
        }
        crate::budget::add_since(crate::budget::Counter::RvQuietNs, started);
    }

    /// The safety net ([`quiet`]): every quiet chunk's write watch asked, no reset; one written was missed
    /// (counted) and is woken, so this harvest's step 1 takes it.
    fn quiet_net(&self, os: &mut impl Os) {
        let started = std::time::Instant::now();
        for c in self.quiet.all() {
            let at = c * quiet::CHUNK;
            if os.written(at as usize, quiet::CHUNK as usize) == Some(true) {
                crate::budget::add(crate::budget::Counter::RvQuietMiss, 1);
                QUIET_MISSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.quiet.wake(at, quiet::CHUNK, |a, l| os.unseal_private(a as usize, l as usize));
            }
        }
        crate::budget::add_since(crate::budget::Counter::RvQuietNs, started);
    }

    /// Whether title address `at` is in a write-watched (private) region (no lock).
    pub(crate) fn watched_private(&self, at: u64) -> bool {
        self.dir.lookup(at).is_some_and(|(_, r)| r.kind == RegionKind::Watched)
    }

    /// Wakes the quiet chunks `[at, at + len)` meets (read-write again, back in step 1): a write that does not
    /// fault into us is coming (the kernel's, a card-written tile's, the mapping about to change), or one
    /// faulted (the handler). How many.
    pub(crate) fn quiet_wake(&self, at: u64, len: u64, os: &mut impl Protect) -> u64 {
        let n = self.quiet.wake(at, len, |a, l| os.protect(a as usize, l as usize, false));
        if n != 0 {
            crate::budget::add(crate::budget::Counter::RvQuietWoken, n);
        }
        n
    }

    /// Card tile `tile` may need a visit whatever the title writes ([`Self::visit_soon`]); called with
    /// its shard held. Nothing unless the review's card candidates are on.
    fn soon(&self, tile: u64) {
        if levers::card_candidates() {
            self.visit_soon.lock().unwrap_or_else(|e| e.into_inner()).insert(tile);
        }
    }

    /// Whether card tile `ct` needs a visit whatever the title wrote: the scan's test.
    fn needs_visit(ct: &CardTile) -> bool {
        if ct.base { ct.acks.iter().any(|a| a.epoch.is_none()) } else { ct.sent.is_none() }
    }

    pub fn put_back(&self, plan: &Plan) {
        self.check_unsent(plan.epoch);
        // (One take a shard: at one shard, one take.)
        self.card.each(&plan.touched, At::PutBack, |c, t| {
            undo_epoch(c, t, plan.epoch);
            self.soon(t);
        });
        for &t in &plan.touched {
            self.force(t, TILE, Src::PutBack);
        }
    }

    pub fn card_tiles(&self) -> usize {
        self.card.len(At::Gauges)
    }

    /// Card-written tiles per 1 GiB mirror window (instruments; tiles of
    /// memory the directory no longer knows are left out). Nothing when the
    /// card lock is taken right now (the watch never waits for a lock).
    pub fn card_windows(&self) -> Vec<(u64, u64)> {
        let mut tiles: Vec<u64> = Vec::new();
        for i in 0..self.card.n() {
            let Some(c) = self.card.try_shard(i, At::Gauges) else { return Vec::new() };
            tiles.extend(c.keys().copied());
        }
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
    #[cfg(test)]
    pub fn both(&self) -> BothGauges {
        self.both_at(false).expect("waited for")
    }

    /// [`both`](Self::both) if the card lock and the physical lock are free
    /// now (the watch never waits for a lock a stalled harvest or landing
    /// may hold).
    pub fn both_now(&self) -> Option<BothGauges> {
        self.both_at(true)
    }

    fn both_at(&self, only_now: bool) -> Option<BothGauges> {
        let now = self.seq.load(std::sync::atomic::Ordering::Relaxed) as u32;
        let mut g = BothGauges::default();
        let mut tiles: std::collections::HashSet<u64> = std::collections::HashSet::new();
        // (Shard by shard.)
        for s in 0..self.card.n() {
            let c = if only_now { self.card.try_shard(s, At::Gauges)? } else { self.card.shard(s, At::Gauges) };
            for ct in c.values() {
                for k in 0..PARTS as usize {
                    let (d, ch) = (ct.both.dirty[k], ct.both.changed[k]);
                    for (i, hit) in [d != 0, ch != 0, within(d, now, RECENT), within(ch, now, RECENT)].into_iter().enumerate() {
                        g.sets[i] += u64::from(hit) * PAGE;
                    }
                }
            }
            tiles.extend(c.keys().copied());
        }
        // (The card lock is let go first: a harvest takes the two in turn, never together.)
        let p = if only_now { self.physical.try_lock(At::Gauges)? } else { self.physical_at(At::Gauges) };
        for &t in &tiles {
            let (view, alias, alias_card) = self.view_kind(&p, t, |a| tiles.contains(&a));
            g.view_tiles += u64::from(view);
            g.view_alias_tiles += u64::from(alias);
            g.view_alias_card_tiles += u64::from(alias_card);
        }
        Some(g)
    }

    /// What the readback ranges `(address, bytes)` of a harvest cover of the
    /// "both" set and of view memory (instruments; changes nothing).
    pub fn readback_counts(&self, ranges: &[(u64, u64)]) -> ReadbackCounts {
        let now = self.seq.load(std::sync::atomic::Ordering::Relaxed) as u32;
        let mut n = ReadbackCounts::default();
        // Card tiles the ranges touch, with the ranges' bytes on each.
        let mut on: Vec<(u64, u64)> = Vec::new();
        {
            let mut c = self.card.cursor(At::Gauges);
            for &(at, len) in ranges {
                n.decl += len;
                let end = at.saturating_add(len);
                let mut a = at;
                while a < end {
                    let tile = a / TILE * TILE;
                    let to = (tile + TILE).min(end);
                    if let Some(ct) = c.tile(tile).get(&tile) {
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
            let p = self.physical_at(At::Gauges);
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
    pub(crate) fn watched(&self, tile: u64) -> bool {
        self.dir.mirror_of(tile).is_some_and(|m| self.dir.is_watched(m / TILE))
    }

    /// A **pre-round**'s look at `ranges` (`[from, to)` title addresses: the
    /// placed descriptor heaps'), between two harvests, on the harvest
    /// worker: asks write watching (with reset) for the watched tiles of the
    /// write-watched regions under the ranges, **remembers** the dirty parts
    /// for the next harvest, and returns them (in address order).
    ///
    /// This is the spine's own write watching, by the same helper
    /// (`Os::write_watch`) and the same runs of watched tiles as step 1 of
    /// [`harvest`](Self::harvest): the spine stays the only caller of write
    /// watching for this memory, and what one call resets the other is told.
    /// Nothing is read, copied or forced here. A range write watching cannot
    /// see is left to the harvest (which takes it whole or by its guards, as
    /// before); view memory and forced tiles are the harvest's alone.
    ///
    /// Nothing is lost between the reset and the note: both happen under the
    /// `early` lock, which the harvest takes to collect what is remembered.
    /// (The harvest worker is the one thread that calls either; the lock
    /// makes it hold for any caller: a harvest that collects before this
    /// call's note waited for it, and one that collected earlier ran its own
    /// write watch before this reset, so these pages are the next one's.)
    pub fn pre_watch(&self, os: &mut impl Os, ranges: &[(u64, u64)]) -> Vec<TileParts> {
        let _reads = self.freeing.read().unwrap_or_else(|e| e.into_inner());
        let mut early = self.early.lock().unwrap_or_else(|e| e.into_inner());
        let mut found: BTreeMap<u64, u16> = BTreeMap::new();
        let mut pages = Vec::new();
        for &(from, to) in ranges {
            for r in self.dir.live_in(from, to) {
                if r.kind != RegionKind::Watched {
                    continue;
                }
                // The region's tiles with a byte of the range, by index.
                let (m0, tiles) = (r.mirror / TILE, r.len / TILE);
                let first = (from.max(r.start) - r.start) / TILE;
                let end = (to.min(r.end()) - r.start).div_ceil(TILE).min(tiles);
                let mut t = first;
                while t < end {
                    if !self.dir.is_watched(m0 + t) {
                        t += 1;
                        continue;
                    }
                    let s = t;
                    while t < end && self.dir.is_watched(m0 + t) {
                        t += 1;
                    }
                    pages.clear();
                    if os.write_watch((r.start + s * TILE) as usize, ((t - s) * TILE) as usize, &mut pages) {
                        for &p in &pages {
                            let p = p as u64;
                            *found.entry(p / TILE * TILE).or_default() |= 1 << ((p % TILE) / PAGE);
                        }
                    }
                }
            }
        }
        for (&t, &m) in &found {
            *early.unseen.entry(t).or_default() |= m;
        }
        found.into_iter().map(|(address, mask)| TileParts { address, mask }).collect()
    }

    /// The subscribers of a pre-round took `parts` (what
    /// [`pre_watch`](Self::pre_watch) returned): each has looked at them, or
    /// keeps what it did not get to for itself. The next harvest still takes
    /// them as dirty, and names in `Plan::seen` those nothing dirtied again.
    /// Not called when a subscriber failed: the parts then stay the harvest's
    /// own finds.
    pub fn early_seen(&self, parts: &[TileParts]) {
        let mut early = self.early.lock().unwrap_or_else(|e| e.into_inner());
        for p in parts {
            let Some(unseen) = early.unseen.get_mut(&p.address) else { continue };
            let moved = *unseen & p.mask;
            *unseen &= !moved;
            if *unseen == 0 {
                early.unseen.remove(&p.address);
            }
            if moved != 0 {
                *early.seen.entry(p.address).or_default() |= moved;
            }
        }
    }

    /// One harvest into `ring` / `memory`. `room` is called when the ring is
    /// full: it waits for landings and says whether to try again (false: the
    /// rest of the harvest is put back for the next one).
    pub fn harvest(&self, epoch: u64, os: &mut impl Os, ring: &Mutex<Ring>, memory: &mut impl RingMemory, room: impl FnMut() -> bool + Send) -> Plan {
        self.harvest_beside(epoch, os, ring, memory, room, || {}, |_| {})
    }

    /// [`harvest`](Self::harvest), calling `before_forced` after steps 1-2
    /// (write watching, view guards) and before step 3 takes the forced
    /// tiles: the caller joins work it ran beside steps 1-2 there (2.8g: the
    /// readback list, whose resends this harvest's step 3 must see); and
    /// handing `beside` the harvest's dirty runs
    /// and parts as soon as they are final (after step 3b, before step 4)
    /// when the harvest has helpers ([`threads`](Self::threads) 2 or more):
    /// the caller starts the subscribers there, beside step 4 (2.8g). They
    /// are the plan's `runs`, `parts` and `seen`. With one thread `beside`
    /// is not called.
    ///
    /// With more than two threads, step 4's plain tiles (no card tile) are
    /// shared out to `threads - 2` helper lanes and the worker (once it is
    /// through its card tiles), which take them a few at a time. What holds:
    /// - every lane reads only after steps 1-3b (the resets and guards) are
    ///   done, on this thread, before the lanes are posted;
    /// - a card tile is visited by the worker alone, under the card lock per
    ///   tile, as before (its read, diff, "last sent" and undo, scatter
    ///   records); a lane that finds a tile has become a card tile since the
    ///   split hands it back, and the worker visits it after the join;
    /// - each tile is visited once (the split, then the cursor), and goes
    ///   whole or not at all (one ring piece a plain tile);
    /// - one ring: pieces under its lock, `room` behind one lock and sticky
    ///   (once it says full, full for this harvest), the scatter windows'
    ///   pieces placed and `close` called once, after every lane joined.
    #[allow(clippy::too_many_arguments)]
    pub fn harvest_beside(
        &self,
        epoch: u64,
        os: &mut impl Os,
        ring: &Mutex<Ring>,
        memory: &mut impl RingMemory,
        mut room: impl FnMut() -> bool + Send,
        before_forced: impl FnOnce(),
        beside: impl FnOnce(Beside),
    ) -> Plan {
        let _reads = {
            let _waiting = super::held::waiting(At::Freeing);
            self.freeing.read().unwrap_or_else(|e| e.into_inner())
        };
        // (Instruments: this harvest's stamp for the "both" set.)
        let seq = (self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1) as u32;
        // What this harvest looks at (`super::scope`): everything, or the
        // tiles its asks named. A tile outside keeps its dirt (the kernel's
        // bit, a view page's mark) for a harvest that wants it.
        let want = std::mem::take(&mut *self.want.lock().unwrap_or_else(|e| e.into_inner()));
        let wanted = |t: u64| want.title(&self.dir, t);
        // Once `room` says no, the ring stays full for this harvest: every
        // later tile that does not fit is put back at once. (Before, each one
        // asked again, and the caller slept a millisecond per ask: with tens
        // of thousands of dirty tiles at a scene load, one harvest took
        // minutes and the line stood at its harvest gate; run s28i-pic.)
        let mut full = false;
        // (Behind a lock: step 4's lanes ask it too, 2.8g.)
        let room_shared = Mutex::new(move || {
            if full {
                return false;
            }
            full = !room();
            !full
        });
        let mut room = || (room_shared.lock().unwrap_or_else(|e| e.into_inner()))();
        // Tile → dirty parts.
        let mut tiles: BTreeMap<u64, u16> = BTreeMap::new();
        let mut whole_unwatched = 0u64;
        // (Instruments: tiles taken whole because write watching failed for
        // them. Nothing says the title wrote them.)
        let mut unwatched: std::collections::HashSet<u64> = std::collections::HashSet::new();
        // 1. Write-watched regions, their bound (or tracked) runs. Its wall
        // is `harvest_watch_ms` (2.8f: a cost every harvest pays whatever it
        // finds).
        let watch_started = std::time::Instant::now();
        let mut pages = Vec::new();
        let quiet_on = quiet::on();
        if quiet_on && epoch % quiet::NET_EVERY == 0 {
            self.quiet_net(os);
        }
        if quiet_on {
            crate::budget::add(crate::budget::Counter::RvQuietChunks, self.quiet.count() as u64);
        }
        for r in self.dir.live() {
            if r.kind != RegionKind::Watched {
                continue;
            }
            let (m0, m1) = (r.mirror / TILE, r.mirror_of(r.end()) / TILE);
            crate::budget::add(crate::budget::Counter::RvWatchWalkTiles, m1.saturating_sub(m0));
            // The runs of looked-at mirror tiles: 64 tiles a step over the bitmaps ([`set_runs`], the review);
            // `VICTORY_WATCH_WORDS=0`: tile by tile, as before.
            let mut looked_runs: Vec<(u64, u64)> = Vec::new();
            if levers::watch_words() {
                set_runs(m0, m1, |w| self.dir.watched_word(w) & want.mirror_word(&self.dir, w), |s, e| looked_runs.push((s, e)));
            } else {
                let mut t = m0;
                let looked = |t: u64| self.dir.is_watched(t) && want.mirror_tile(&self.dir, t);
                while t < m1 {
                    if !looked(t) {
                        t += 1;
                        continue;
                    }
                    let s = t;
                    while t < m1 && looked(t) {
                        t += 1;
                    }
                    looked_runs.push((s, t));
                }
            }
            // (Quiet chunks: this pass's look at each chunk of the region, tiles looked at and whether a page was
            // found written or a call failed; tallied below for the chunks the region holds whole.)
            let mut chunk_looks: std::collections::BTreeMap<u64, (u64, bool)> = std::collections::BTreeMap::new();
            for (s, t) in looked_runs {
                let (run_at, run_len) = (r.start + (s - m0) * TILE, (t - s) * TILE);
                crate::budget::add(crate::budget::Counter::WatchTrackedBytes, self.dir.tracked_count(s, t) * TILE);
                // Quiet chunks (`quiet`, `VICTORY_QUIET=1`) are left out: their pages fault before a write lands.
                let pieces = if quiet_on { self.quiet.pieces(run_at, run_len) } else { vec![(run_at, run_len)] };
                crate::budget::add(crate::budget::Counter::RvQuietSkippedBytes, run_len - pieces.iter().map(|p| p.1).sum::<u64>());
                for (at, len) in pieces {
                crate::budget::add(crate::budget::Counter::WatchBytes, len);
                    pages.clear();
                    let os_started = std::time::Instant::now();
                    let watched_ok = os.write_watch(at as usize, len as usize, &mut pages);
                    crate::budget::add_since(crate::budget::Counter::RvWatchOsNs, os_started);
                    crate::budget::add(crate::budget::Counter::RvWatchCalls, 1);
                    crate::budget::add(crate::budget::Counter::RvWatchFound, pages.len() as u64);
                    // (The review: the extent a scan of hot memory only would walk: the 2 MiB chunks of the
                    // range holding a page found written. Pages come back ascending.)
                    {
                        const CHUNK: u64 = 2 << 20;
                        let (lo, hi) = (at, at + len);
                        let mut last = u64::MAX;
                        let mut hot = 0u64;
                        for &p in &pages {
                            let c = p as u64 / CHUNK;
                            if c != last {
                                last = c;
                                hot += ((c + 1) * CHUNK).min(hi) - (c * CHUNK).max(lo);
                            }
                        }
                        crate::budget::add(crate::budget::Counter::RvWatchHotBytes, hot);
                    }
                    if watched_ok {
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
                        let p = self.physical_at(At::HarvestUnwatched);
                        for k in 0..len / TILE {
                            let t = at + k * TILE;
                            if p.page_at(t as usize).is_some() {
                                continue;
                            }
                            whole_unwatched += 1;
                            tiles.insert(t, WHOLE);
                            unwatched.insert(t);
                        }
                    }
                if quiet_on {
                    let mut a = at;
                    while a < at + len {
                        let c = a / quiet::CHUNK;
                        let to = ((c + 1) * quiet::CHUNK).min(at + len);
                        let e = chunk_looks.entry(c).or_insert((0, false));
                        e.0 += (to - a) / TILE;
                        e.1 |= !watched_ok;
                        a = to;
                    }
                    for &p in &pages {
                        if let Some(e) = chunk_looks.get_mut(&(p as u64 / quiet::CHUNK)) {
                            e.1 = true;
                        }
                    }
                }
                }
            }
            // A chunk the region holds whole is clean this pass if every watched tile of it was looked at and
            // nothing was found written; found written, it starts again; looked at in part, it is left as it was.
            for (c, (looked, written)) in chunk_looks {
                let (at, end) = (c * quiet::CHUNK, (c + 1) * quiet::CHUNK);
                if at < r.start || end > r.end() {
                    continue;
                }
                let first = m0 + (at - r.start) / TILE;
                let mut watched = 0u64;
                set_runs(first, first + quiet::CHUNK / TILE, |w| self.dir.watched_word(w), |a, b| watched += b - a);
                self.quiet.note_chunk(c, written, looked == watched);
            }
        }
        if quiet_on {
            self.quiet_make_due(os);
        }
        crate::budget::add_since(crate::budget::Counter::HarvestWatchNs, watch_started);
        // 1b. What pre-rounds found since the last harvest (their write
        // watch is reset: this is all that says these pages were written).
        // Parts no subscriber took are this harvest's own finds; parts they
        // took are merged after step 3, which tells whether anything else
        // names them. (Collected after this harvest's own write watch, under
        // the lock a pre-round holds over its reset and its note.)
        let early = {
            let mut e = self.early.lock().unwrap_or_else(|e| e.into_inner());
            let mut early = std::mem::take(&mut *e);
            if !want.is_all() {
                // Parts outside the want stay remembered for a harvest that wants them.
                e.unseen = early.unseen.extract_if(.., |&t, _| !wanted(t)).collect();
                e.seen = early.seen.extract_if(.., |&t, _| !wanted(t)).collect();
            }
            early
        };
        for (&t, &m) in &early.unseen {
            *tiles.entry(t).or_default() |= m;
        }
        // 2. View memory (guard, then read below). Its wall is
        // `harvest_views_ms` (2.8f).
        let views_started = std::time::Instant::now();
        let views = {
            let mut p = self.physical_at(At::HarvestViews);
            p.take_dirty_in(os, |a| self.watched(a as u64), |a| wanted(a as u64))
        };
        crate::budget::add_since(crate::budget::Counter::HarvestViewsNs, views_started);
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
        before_forced();
        let step3_started = std::time::Instant::now();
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
        // 3b. The parts the pre-rounds' subscribers took: dirty for this
        // harvest like any other (their bytes go up, every subscriber gets
        // them). Those nothing above names are told apart (`Plan::seen`): no
        // write came to them after the pre-round's reset.
        let mut seen: Vec<TileParts> = Vec::new();
        for (&t, &m) in &early.seen {
            let now = tiles.entry(t).or_default();
            let only = m & !*now;
            *now |= m;
            if only != 0 && self.watched(t) {
                seen.push(TileParts { address: t, mask: only });
            }
        }
        // (2.8g) The dirty runs and parts are final here: with helpers, the
        // subscribers start now, beside step 4.
        crate::budget::add_since(crate::budget::Counter::RvStep3ForcedNs, step3_started);
        let beside_started = std::time::Instant::now();
        let threads = self.threads();
        let early_out = (threads >= 2).then(|| {
            let parts: Vec<TileParts> = tiles.iter().filter(|&(&t, &m)| m != 0 && self.watched(t)).map(|(&t, &m)| TileParts { address: t, mask: m }).collect();
            let runs = runs_of(parts.iter().map(|p| p.address));
            let b = Beside { runs: std::sync::Arc::new(runs), parts: std::sync::Arc::new(parts), seen: std::sync::Arc::new(seen.clone()) };
            beside(b.clone());
            b
        });
        crate::budget::add_since(crate::budget::Counter::RvStep3BesideNs, beside_started);
        let busy_started = std::time::Instant::now();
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
        // Read only by the gap join (`VICTORY_SYNC_JOIN=1`, off by default): without it the snapshot is
        // not taken at all (it was every harvest's walk of every in-flight and handed tile, under the
        // in-flight lock, for nothing).
        let busy: std::collections::HashSet<u64> = if !self.join_gaps {
            std::collections::HashSet::new()
        } else {
            let f = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            let mut b = f.tiles();
            b.extend(super::narrow::pending_tiles());
            b
        };
        // Merge mode's audit: the copies that came back, checked against title memory now that this
        // harvest's dirty tiles are known.
        self.audit_check(&tiles, os, &wanted);
        // The scope check: picks this harvest takes again are void.
        self.check_moved(&tiles);
        crate::budget::add_since(crate::budget::Counter::RvStep3BusyNs, busy_started);
        // Lanes (2.8g): more than two threads, and a platform that reads and
        // writes the ring from several threads.
        // SAFETY (both `shared` calls): the handle is used only inside this
        // call, while `memory` is borrowed by it; lanes write only pieces the
        // allocator gave them.
        let lanes = if threads > 2 && os.shared_read().is_some() && unsafe { memory.shared() }.is_some() { threads - 2 } else { 0 };
        // With lanes: the card tiles of this harvest (the worker's), as of
        // the scan; every other tile is a plain one (the lanes').
        let mut card_set: std::collections::HashSet<u64> = std::collections::HashSet::new();
        crate::budget::add_since(crate::budget::Counter::RvStep3Ns, step3_started);
        let cardscan_started = std::time::Instant::now();
        let tiles_before_scan = tiles.len();
        if lanes == 0 && levers::card_candidates() {
            // The review's candidates: the tiles that may need a visit, by shard, each looked at under
            // its shard; those that still may are kept for the next scan. Once a frame (every 32nd
            // harvest) every card tile is looked at too, and a tile that needs a visit the candidates
            // did not name is counted (`rv_cardscan_miss`, must stay 0) and taken.
            let mut cands: Vec<u64> = std::mem::take(&mut *self.visit_soon.lock().unwrap_or_else(|e| e.into_inner())).into_iter().collect();
            cands.sort_unstable_by_key(|&t| (self.card.of(t), t));
            crate::budget::add(crate::budget::Counter::RvCardScanTiles, cands.len() as u64);
            let mut keep: Vec<u64> = Vec::new();
            let mut k = 0;
            while k < cands.len() {
                let i = self.card.of(cands[k]);
                let card = self.card.shard(i, At::HarvestScan);
                while k < cands.len() && self.card.of(cands[k]) == i {
                    let t = cands[k];
                    if card.get(&t).is_some_and(Self::needs_visit) {
                        tiles.entry(t).or_insert(0);
                        keep.push(t);
                    }
                    k += 1;
                }
            }
            if !keep.is_empty() {
                self.visit_soon.lock().unwrap_or_else(|e| e.into_inner()).extend(keep);
            }
            // (Native tests: at every harvest, and a miss fails the test.)
            if cfg!(test) || epoch % 32 == 0 {
                let mut missed = 0u64;
                for i in 0..self.card.n() {
                    let card = self.card.shard(i, At::HarvestScan);
                    let named = self.visit_soon.lock().unwrap_or_else(|e| e.into_inner());
                    for (&t, ct) in card.iter() {
                        if Self::needs_visit(ct) && !tiles.contains_key(&t) && !named.contains(&t) {
                            missed += 1;
                            tiles.insert(t, 0);
                        }
                    }
                }
                debug_assert_eq!(missed, 0, "the card candidates missed a tile that needs a visit");
                crate::budget::add(crate::budget::Counter::RvCardScanMiss, missed);
                CARD_SCAN_MISSED.fetch_add(missed, std::sync::atomic::Ordering::Relaxed);
            }
        } else {
            // (Shard by shard: at one shard, one take, as before.)
            for i in 0..self.card.n() {
                let card = self.card.shard(i, At::HarvestScan);
                crate::budget::add(crate::budget::Counter::RvCardScanTiles, card.len() as u64);
                for (&t, ct) in card.iter() {
                    // (A base tile, merge mode, keeps no "last sent": it comes when it is dirty, or when a
                    // landing left acks for its next visit.)
                    if Self::needs_visit(ct) {
                        tiles.entry(t).or_insert(0);
                    }
                }
                if lanes != 0 {
                    card_set.extend(tiles.keys().copied().filter(|&t| self.card.of(t) == i && card.contains_key(&t)));
                }
            }
        }
        crate::budget::add(crate::budget::Counter::RvCardScanHits, (tiles.len() - tiles_before_scan) as u64);
        crate::budget::add(crate::budget::Counter::RvDirtyTiles, tiles.len() as u64);
        crate::budget::add_since(crate::budget::Counter::RvCardScanNs, cardscan_started);
        let snap_started = std::time::Instant::now();
        // P (2.8k, `VICTORY_SEALED_ONCE`, on unless 0): the addresses showing a page
        // sealed for another tile, as one snapshot under one physical take,
        // after the scan let go of every shard and before any tile visit or
        // lane. No seal is created during step 4 (only the labels seal,
        // before step 1), and every later change of the physical map only
        // removes seals, so the snapshot is a superset of what any tile
        // visit would find (checked below by the seals-created count).
        // None: the per-tile take, as before.
        let seals_at_snapshot = self.seals_created.load(std::sync::atomic::Ordering::Acquire);
        let aliased: Option<std::collections::HashSet<usize>> = (self.card_lock() & card_lock::SEALED_ONCE != 0).then(|| {
            if SEALED.load(std::sync::atomic::Ordering::Relaxed) != 0 && self.aliased_n.load(std::sync::atomic::Ordering::Acquire) != 0 {
                self.physical_at(At::HarvestTile).sealed_elsewhere()
            } else {
                std::collections::HashSet::new()
            }
        });
        let aliased = aliased.as_ref();
        let (order, plain): (Vec<(u64, u16)>, Vec<(u64, u16)>) =
            if lanes != 0 { tiles.iter().map(|(&t, &m)| (t, m)).partition(|(t, _)| card_set.contains(t)) } else { (tiles.iter().map(|(&t, &m)| (t, m)).collect(), Vec::new()) };
        // Reads and ring writes: through the shared handles once there are
        // lanes (the worker's own included), else as before.
        let mut rd = match os.shared_read() {
            Some(r) if lanes != 0 => Rd::Shared(r),
            _ => Rd::Own(&mut *os),
        };
        let shared_read = match &rd {
            Rd::Shared(r) => Some(*r),
            Rd::Own(_) => None,
        };
        let mut shared_mem = if lanes != 0 { unsafe { memory.shared() } } else { None };
        let lane_mem = shared_mem;
        let memory: &mut dyn RingMemory = match &mut shared_mem {
            Some(m) => m,
            None => memory,
        };
        let mut scratch = vec![0u8; TILE as usize];
        let mut put_back: Vec<(u64, u16)> = Vec::new();
        // (Of `put_back`: tiles showing a page sealed for another tile, not
        // for want of ring room; 2.8k: such a harvest is still whole.)
        let mut sealed_puts = 0u64;
        let scatter_on = self.scatter.load(std::sync::atomic::Ordering::Acquire);
        let compare_on = self.compares();
        let merge_on = self.merges();
        let mut bufs = self.scatter_bufs.lock().unwrap_or_else(|e| e.into_inner());
        let ScatterBufs { windows, active, long, acks: ack_records, ack_tiles, ack_reserved, merge_reserved } = &mut *bufs;
        // Every harvest starts with no record and no ring promise. A harvest
        // that panicked after committing records (the worker survives it)
        // would else leave them, and their promised ring room, to be sent
        // with this one's: two records for one dword in one dispatch, and
        // the dead one's value could win. (Nothing to do on the normal path:
        // a harvest empties both when it ends.)
        {
            let stale = !active.is_empty() || windows.iter().any(|w| !w.records.is_empty() || !w.tiles.is_empty() || w.reserved != 0);
            if stale {
                tracing::error!("harvest: scatter records left by a harvest that did not finish are dropped");
                for win in windows.iter_mut() {
                    win.records.clear();
                    win.tiles.clear();
                    win.reserved = 0;
                    win.bytes = 0;
                }
                active.clear();
            }
            long.clear();
            ack_records.clear();
            ack_tiles.clear();
            *ack_reserved = 0;
            *merge_reserved = 0;
            ring.lock().unwrap_or_else(|e| e.into_inner()).drop_promises();
        }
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
        // Reading, diffing and copying into the ring, tile by tile, and the
        // scatter windows' records: `harvest_read_ms` (2.8f).
        crate::budget::add_since(crate::budget::Counter::RvSnapNs, snap_started);
        let read_started = std::time::Instant::now();
        // The lanes (2.8g): plain tiles, a few at a time off one cursor.
        let cursor = std::sync::atomic::AtomicUsize::new(0);
        let lane_outs: Vec<Mutex<LaneOut>> = (0..=lanes).map(|_| Mutex::new(LaneOut::default())).collect();
        let lane = |k: usize| {
            let started = std::time::Instant::now();
            let (Some(reader), Some(mem)) = (shared_read, lane_mem) else { return };
            let mut out = LaneOut::default();
            loop {
                let i = cursor.fetch_add(LANE_CHUNK, std::sync::atomic::Ordering::Relaxed);
                if i >= plain.len() {
                    break;
                }
                for &(tile, mask) in &plain[i..(i + LANE_CHUNK).min(plain.len())] {
                    self.plain_tile(tile, mask, checked.contains(&tile), aliased, reader, &mem, ring, &room_shared, &mut out);
                }
            }
            out.ns = started.elapsed().as_nanos() as u64;
            *lane_outs[k].lock().unwrap_or_else(|e| e.into_inner()) = out;
        };
        // SAFETY: joined below, or dropped (which waits) if this unwinds:
        // never forgotten.
        let mut posted = if lanes != 0 { Some(unsafe { self.helpers.post_lanes(1, lanes, "step 4 plain tiles", &lane) }) } else { None };
        // The worker's visits: every tile (one thread), or the card tiles
        // and, after the join, those a lane handed back. Each visit's time
        // goes to the card or the plain tiles (`harvest_card_ms`,
        // `harvest_plain_ms`): `tick` is the visit under way and whether it
        // is a card tile's.
        let mut queue = order;
        let mut next = 0;
        let (mut card_ns, mut plain_ns, mut join_ns) = (0u64, 0u64, 0u64);
        let mut tick: Option<(std::time::Instant, bool)> = None;
        let account = |tick: &mut Option<(std::time::Instant, bool)>, card_ns: &mut u64, plain_ns: &mut u64| {
            if let Some((at, card)) = tick.take() {
                *if card { card_ns } else { plain_ns } += at.elapsed().as_nanos() as u64;
            }
        };
        loop {
            account(&mut tick, &mut card_ns, &mut plain_ns);
            if next == queue.len() {
                let Some(p) = posted.take() else { break };
                // Through the card tiles: the worker takes plain tiles too,
                // then joins the lanes and takes what they handed back.
                lane(0);
                let joined = std::time::Instant::now();
                {
                    let _waiting = super::held::waiting(At::HelperJoin);
                    p.join();
                }
                join_ns += joined.elapsed().as_nanos() as u64;
                for o in &lane_outs {
                    let o = std::mem::take(&mut *o.lock().unwrap_or_else(|e| e.into_inner()));
                    plan.copies.extend(o.copies);
                    plan.bytes += o.bytes;
                    plan.tiles += o.tiles;
                    plan.touched.extend(o.touched);
                    put_back.extend(o.put_back);
                    sealed_puts += o.sealed;
                    queue.extend(o.late);
                    plain_ns += o.ns;
                }
                continue;
            }
            let (tile, mask) = queue[next];
            next += 1;
            tick = Some((std::time::Instant::now(), false));
            let Some(mirror) = self.bound_mirror(tile) else { continue };
            plan.tiles += 1;
            let copies_before = plan.copies.len();
            // (A card tile with records in this plan and no copy.)
            let mut records_only = false;
            // The card lock per tile, and never while waiting for ring room
            // (a landing needs it, and only landings free ring room): a card
            // tile that finds the ring full goes up at the next harvest.
            // A page sealed for another tile, shown here (a bind or a force
            // since the worker's look before this harvest, card-written here
            // too or not): its bytes are not in title memory. Put back: the
            // next harvest's worker fetches that tile first
            // (`sealed_behind_forced`; counted `sealed_put_back`).
            if self.sealed_elsewhere(tile, aliased) {
                instr::add(instr::N::SealedPutBack, 1);
                put_back.push((tile, mask));
                sealed_puts += 1;
                continue;
            }
            let mut card = self.card.lock(tile, At::HarvestTile);
            if !card.contains_key(&tile) {
                drop(card);
                if !self.copy_parts(tile, mirror, mask, checked.contains(&tile), &mut rd, memory, &mut plan, &mut alloc, &mut room) {
                    put_back.push((tile, mask));
                }
                if plan.copies.len() > copies_before {
                    plan.touched.push(tile);
                }
                continue;
            }
            if let Some(t) = tick.as_mut() {
                t.1 = true;
            }
            if card.get(&tile).is_some_and(|ct| ct.label == Label::Sealed) {
                // Sealed (2.8d): no title store can be there (it would have
                // faulted and fetched first); a bind's or a forced range's
                // mark is left alone, the mirror holds everything.
                drop(card);
                instr::add(instr::N::HarvestSkipSealed, 1);
                continue;
            }
            match card.get_mut(&tile) {
                Some(ct) if ct.base => {
                    // Merge mode ([`merge`]): the dirty parts go up whole, read once, straight into the
                    // ring; the card merges them against the base. The acks of the landings since the
                    // tile's last visit ride the same list, ahead of the merge, and the parts they touch
                    // go up with them (read here, after those landings' stores: the shard is held).
                    let Some(slot) = ct.place.live() else {
                        // (Never: a base tile's slot is filled.) No base: whole again.
                        ct.base = false;
                        ct.acks.clear();
                        self.soon(tile);
                        put_back.push((tile, WHOLE));
                        continue;
                    };
                    // (The "both" set's dirty stamps: the seals' "recent" rule reads them.)
                    let by_title = if unwatched.contains(&tile) {
                        0
                    } else if forced_by.contains_key(&tile) {
                        title_parts.get(&tile).copied().unwrap_or(0)
                    } else {
                        mask
                    };
                    for (k, d) in ct.both.dirty.iter_mut().enumerate() {
                        if by_title & (1 << k) != 0 {
                            *d = seq;
                        }
                    }
                    let up = mask | merge::unsent_parts(&ct.acks);
                    if up != 0 {
                        let from = ack_records.len();
                        merge::unsent_records(&ct.acks, ack_records);
                        let need = ((ack_records.len() - from) as u64 * merge::ACK_BYTES).next_multiple_of(16);
                        let runs = part_runs(up);
                        let total: u64 = runs.iter().map(|(p0, p1)| (p1 - p0) * PAGE).sum();
                        // (The merge's entries: one a part, placed when the harvest's are all known.)
                        let entries = total / PAGE * merge::ENTRY_BYTES;
                        // Room first, never waited for (a landing needs this shard): the tile whole or
                        // not at all.
                        let at = {
                            let mut r = ring.lock().unwrap_or_else(|e| e.into_inner());
                            if r.reserve(need + entries) {
                                let at = r.alloc(total);
                                if at.is_none() {
                                    r.unreserve(need + entries);
                                }
                                at
                            } else {
                                None
                            }
                        };
                        let Some(mut at) = at else {
                            ack_records.truncate(from);
                            put_back.push((tile, mask));
                            continue;
                        };
                        *ack_reserved += need;
                        *merge_reserved += entries;
                        plan.bytes += total;
                        plan.merged += 1;
                        for (p0, p1) in runs {
                            let len = (p1 - p0) * PAGE;
                            rd.read((tile + p0 * PAGE) as usize, memory.bytes(at, len), checked.contains(&tile));
                            plan.merges.push(MergeCopy { ring: at, mirror: mirror + p0 * PAGE, base: u64::from(slot) * TILE + p0 * PAGE, len, title: tile });
                            at += len;
                        }
                        for a in ct.acks.iter_mut().filter(|a| a.epoch.is_none()) {
                            a.epoch = Some(epoch);
                        }
                        if ack_records.len() > from {
                            ack_tiles.push((tile, mirror));
                        }
                        ct.visited = epoch;
                        ct.moved += 1;
                        records_only = true;
                    }
                }
                Some(CardTile { sent: Some(sent), undo, both, place, .. }) => {
                    plan.diffed += 1;
                    plan.noslot += u64::from(merge_on);
                    // The slot of `R` that takes our copies into this tile too.
                    let live = if compare_on { place.live() } else { None };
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
                        rd.read(tile as usize + from, &mut scratch[from..to], checked.contains(&tile));
                    }
                    let mut runs = changed(&scratch, sent, mask);
                    // (Instruments, the "both" set: parts the title dirtied,
                    // parts with a changed byte.)
                    // A tile taken whole for failed write watching is not
                    // "dirtied by the title" (it comes whole at every
                    // harvest, written or not), forced as well or not.
                    let by_title = if unwatched.contains(&tile) {
                        0
                    } else if forced_by.contains_key(&tile) {
                        title_parts.get(&tile).copied().unwrap_or(0)
                    } else {
                        mask
                    };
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
                    if runs.is_empty() {
                        // Nothing differs.
                    } else if scatter_on {
                        // Short runs as records of the tile's window, long
                        // ones as copies; the tile whole or not at all.
                        let w = (super::scatter::window_of(mirror).0 / super::scatter::WINDOW) as usize;
                        if windows.len() <= w {
                            windows.resize_with(w + 1, WindowBuf::default);
                        }
                        let win = &mut windows[w];
                        let start = win.records.len();
                        super::scatter::tile_records(
                            mirror,
                            runs.iter().filter(|&&(a, b)| b - a <= SCATTER_RUN).map(|&(a, b)| (a as u32, &scratch[a..b])),
                            &mut win.records,
                        );
                        // Room first: the records' (promised; their piece is
                        // placed when the window's count is known) and the
                        // long runs' pieces. Never waited for (see above).
                        let need = (win.records.len() as u64 * super::scatter::RECORD_BYTES).next_multiple_of(16) - win.reserved;
                        long.clear();
                        let fits = {
                            let mut r = ring.lock().unwrap_or_else(|e| e.into_inner());
                            let mut ok = r.reserve(need);
                            if ok {
                                for &(a, b) in runs.iter().filter(|&&(a, b)| b - a > SCATTER_RUN) {
                                    match r.alloc((b - a) as u64) {
                                        Some(at) => long.push(at),
                                        None => {
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                if !ok {
                                    // shortcut: pieces taken for its long
                                    // runs so far stay taken until this
                                    // harvest lands (ledger).
                                    r.unreserve(need);
                                }
                            }
                            ok
                        };
                        if fits {
                            win.reserved += need;
                            let mut visit = Undo::new(epoch, &runs);
                            let mut pieces = long.iter();
                            for &(a, b) in &runs {
                                visit.push(a, &sent[a..b]);
                                sent[a..b].copy_from_slice(&scratch[a..b]);
                                plan.counts.diffed_copies[origin] += 1;
                                plan.counts.card_copy(a, b, &mut last_dword);
                                if b - a > SCATTER_RUN {
                                    let (at, len) = (*pieces.next().expect("a piece for every long run"), (b - a) as u64);
                                    memory.bytes(at, len).copy_from_slice(&scratch[a..b]);
                                    plan.copies.push(SyncCopy { ring: at, mirror: mirror + a as u64, len });
                                    if let Some(slot) = live {
                                        plan.refs.push(RefCopy { ring: at, at: u64::from(slot) * TILE + a as u64, len, table: false, mirror });
                                    }
                                    plan.bytes += len;
                                } else {
                                    // (The bytes sent, not the records' 8 a dword.)
                                    plan.bytes += (b - a) as u64;
                                    win.bytes += (b - a) as u64;
                                }
                            }
                            undo.push(visit);
                            if win.records.len() > start {
                                if win.tiles.is_empty() {
                                    active.push(w);
                                }
                                win.tiles.push((tile, mirror));
                                records_only = true;
                            }
                        } else {
                            win.records.truncate(start);
                            put_back.push((tile, mask));
                        }
                    } else {
                        let mut visit = Undo::new(epoch, &runs);
                        for (a, b) in runs {
                            let len = (b - a) as u64;
                            let Some(at) = alloc(len, &mut plan, &mut || false) else {
                                put_back.push((tile, mask));
                                break;
                            };
                            memory.bytes(at, len).copy_from_slice(&scratch[a..b]);
                            visit.push(a, &sent[a..b]);
                            sent[a..b].copy_from_slice(&scratch[a..b]);
                            plan.copies.push(SyncCopy { ring: at, mirror: mirror + a as u64, len });
                            if let Some(slot) = live {
                                plan.refs.push(RefCopy { ring: at, at: u64::from(slot) * TILE + a as u64, len, table: false, mirror });
                            }
                            plan.counts.diffed_copies[origin] += 1;
                            plan.counts.card_copy(a, b, &mut last_dword);
                        }
                        if !visit.old.is_empty() {
                            undo.push(visit);
                        }
                    }
                }
                Some(ct @ CardTile { sent: None, .. }) => {
                    // First harvest since the card was said to write it (or
                    // since the tile showed something else): the whole tile
                    // goes up from one read, and those same bytes are "last
                    // sent". (Two reads would let a title write between them
                    // into "last sent" without reaching the mirror.)
                    rd.read(tile as usize, &mut scratch, true);
                    // With the compare on, the tile's entry of the slot
                    // tables rides the same list (4 ring bytes, taken first
                    // and not counted as title bytes).
                    let entry = if compare_on { ring.lock().unwrap_or_else(|e| e.into_inner()).alloc(4) } else { None };
                    if compare_on && entry.is_none() {
                        put_back.push((tile, WHOLE));
                        continue;
                    }
                    let Some(at) = alloc(TILE, &mut plan, &mut || false) else {
                        put_back.push((tile, WHOLE));
                        continue;
                    };
                    memory.bytes(at, TILE).copy_from_slice(&scratch);
                    plan.copies.push(SyncCopy { ring: at, mirror, len: TILE });
                    if let Some(entry) = entry {
                        // Its slot (taken now if it has none and `R` has
                        // room), filled by a second copy of the same bytes;
                        // the table says the slot, or "no slot".
                        let slot = match self.refs.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                            Some(slots) => {
                                let slot = ct.place.whole_send(slots, epoch);
                                match slot {
                                    // `R`'s tiles are bound ahead of the
                                    // slots handed out (C2), before this
                                    // harvest's sync list is sent.
                                    Some(s) => slots.grow(s, super::bind_reference),
                                    None => self.ref_full(slots.count()),
                                }
                                slot
                            }
                            None => None,
                        };
                        memory.bytes(entry, 4).copy_from_slice(&slot.unwrap_or(compare::NO_SLOT).to_le_bytes());
                        plan.refs.push(RefCopy { ring: entry, at: mirror / TILE * 4, len: 4, table: true, mirror });
                        if let Some(slot) = slot {
                            plan.refs.push(RefCopy { ring: at, at: u64::from(slot) * TILE, len: TILE, table: false, mirror });
                        }
                    }
                    plan.counts.card_first += 1;
                    plan.counts.card_copy(0, TILE as usize, &mut None);
                    if merge_on && ct.place.filled_in(epoch) {
                        // Merge mode: the slot the list fills is the tile's base from here on, and no
                        // "last sent" is kept. (Landings of finds that ran before this fill skip the
                        // tile: `TileRef::ready`.)
                        ct.base = true;
                        ct.acks.clear();
                        ct.undo.clear();
                        ct.visited = epoch;
                        ct.moved += 1;
                    } else {
                        ct.sent = Some(scratch.clone().into_boxed_slice());
                        ct.undo.retain(|u| u.epoch > landed_after);
                        ct.undo.push(Undo::whole(epoch));
                    }
                }
                None => {}
            }
            // (The audit: something of the tile was sent.)
            if (plan.copies.len() > copies_before || records_only)
                && let Some(ct) = card.get_mut(&tile)
            {
                ct.moved += 1;
            }
            drop(card);
            if plan.copies.len() > copies_before || records_only {
                plan.touched.push(tile);
            }
        }
        // The records, one piece of the ring a window (the room was promised
        // tile by tile).
        for w in active.drain(..) {
            let win = &mut windows[w];
            let bytes = win.records.len() as u64 * super::scatter::RECORD_BYTES;
            let placed = ring.lock().unwrap_or_else(|e| e.into_inner()).place(std::mem::take(&mut win.reserved));
            match placed {
                Some(at) => {
                    memory.bytes(at, bytes).copy_from_slice(super::scatter::as_bytes(&win.records));
                    plan.scatter.push(ScatterPiece { window: w as u64 * super::scatter::WINDOW, ring: at, count: win.records.len() as u32 });
                }
                None => {
                    // No room for the window's records after all: every tile
                    // with records in it is put back as a lost plan's tiles
                    // are, its long runs' copies with it (a tile goes whole
                    // or not at all).
                    tracing::error!(window = w, tiles = win.tiles.len(), "harvest: no ring room for a window's promised scatter records; its tiles go up at the next harvest");
                    let mirrors: std::collections::HashSet<u64> = win.tiles.iter().map(|&(_, m)| m).collect();
                    let mut lost = 0;
                    plan.copies.retain(|c| {
                        let gone = mirrors.contains(&(c.mirror / TILE * TILE));
                        lost += u64::from(gone) * c.len;
                        !gone
                    });
                    plan.refs.retain(|c| !mirrors.contains(&c.mirror));
                    plan.bytes -= lost + win.bytes;
                    let titles: Vec<u64> = win.tiles.iter().map(|&(t, _)| t).collect();
                    self.card.each(&titles, At::HarvestWindow, |c, t| {
                        undo_epoch(c, t, epoch);
                        self.soon(t);
                    });
                    for &(t, _) in &win.tiles {
                        put_back.push((t, WHOLE));
                    }
                    let titles: std::collections::HashSet<u64> = win.tiles.iter().map(|&(t, _)| t).collect();
                    plan.touched.retain(|t| !titles.contains(t));
                }
            }
            win.records.clear();
            win.tiles.clear();
            win.bytes = 0;
        }
        // Merge mode: the acks, one piece of the ring (its room was promised tile by tile).
        if !ack_records.is_empty() || *ack_reserved != 0 {
            let bytes = ack_records.len() as u64 * merge::ACK_BYTES;
            let placed = ring.lock().unwrap_or_else(|e| e.into_inner()).place(std::mem::take(ack_reserved));
            match placed {
                Some(at) if !ack_records.is_empty() => {
                    memory.bytes(at, bytes).copy_from_slice(merge::ack_bytes(ack_records));
                    plan.acks = Some(AckPiece { ring: at, count: ack_records.len() as u32 });
                }
                Some(_) => {}
                None => {
                    // No room for the promised records after all: every tile with acks in this plan is
                    // put back as a lost plan's tiles are (its acks wait for its next visit again, its
                    // parts go with them: a tile goes whole or not at all).
                    tracing::error!(tiles = ack_tiles.len(), "harvest: no ring room for the promised ack records; their tiles go up at the next harvest");
                    let mirrors: std::collections::HashSet<u64> = ack_tiles.iter().map(|&(_, m)| m).collect();
                    let mut lost = 0;
                    plan.merges.retain(|c| {
                        let gone = mirrors.contains(&(c.mirror / TILE * TILE));
                        lost += u64::from(gone) * c.len;
                        !gone
                    });
                    plan.bytes -= lost;
                    let titles: Vec<u64> = ack_tiles.iter().map(|&(t, _)| t).collect();
                    self.card.each(&titles, At::HarvestWindow, |c, t| {
                        undo_epoch(c, t, epoch);
                        self.soon(t);
                    });
                    for &t in &titles {
                        put_back.push((t, WHOLE));
                    }
                    let titles: std::collections::HashSet<u64> = titles.into_iter().collect();
                    plan.touched.retain(|t| !titles.contains(t));
                }
            }
            ack_records.clear();
            ack_tiles.clear();
        }
        // Merge mode: the merges' entries, one piece of the ring a mirror window (their room was promised
        // part by part; what tiles put back above had promised is taken back).
        if !plan.merges.is_empty() || *merge_reserved != 0 {
            let mut by: BTreeMap<u64, Vec<[u32; 4]>> = BTreeMap::new();
            for c in &plan.merges {
                for k in 0..c.len / PAGE {
                    let (window, dword) = super::scatter::window_of(c.mirror + k * PAGE);
                    by.entry(window).or_default().push(merge::entry(c.ring + k * PAGE, dword, c.base + k * PAGE));
                }
            }
            let need: u64 = by.values().map(|e| e.len() as u64 * merge::ENTRY_BYTES).sum();
            let promised = std::mem::take(merge_reserved);
            debug_assert!(need <= promised, "more merge entries than promised");
            let mut lost: Vec<u64> = Vec::new();
            {
                let mut r = ring.lock().unwrap_or_else(|e| e.into_inner());
                r.unreserve(promised.saturating_sub(need));
                for (window, entries) in &by {
                    let bytes = entries.len() as u64 * merge::ENTRY_BYTES;
                    match if promised >= need { r.place(bytes) } else { None } {
                        Some(at) => {
                            memory.bytes(at, bytes).copy_from_slice(merge::entry_bytes(entries));
                            plan.merge_lists.push(ScatterPiece { window: *window, ring: at, count: entries.len() as u32 });
                        }
                        None => lost.push(*window),
                    }
                }
            }
            if !lost.is_empty() {
                // No room for a window's promised entries after all: its parts do not go, and their tiles
                // are forced. (Acks of theirs that ride this list still apply: an ack only moves a base
                // that holds what the landing knew, and the forced upload follows it a harvest later.)
                tracing::error!(windows = lost.len(), "harvest: no ring room for the promised merge entries; their tiles go up at the next harvest");
                let mut gone = 0;
                plan.merges.retain(|c| {
                    let out = lost.contains(&super::scatter::window_of(c.mirror).0);
                    if out {
                        gone += c.len;
                        put_back.push((c.title, WHOLE));
                    }
                    !out
                });
                plan.bytes -= gone;
            }
        }
        drop(bufs);
        crate::budget::add_since(crate::budget::Counter::HarvestReadNs, read_started);
        crate::budget::add(crate::budget::Counter::HarvestCardNs, card_ns);
        crate::budget::add(crate::budget::Counter::HarvestPlainNs, plain_ns);
        crate::budget::add(crate::budget::Counter::HarvestJoinNs, join_ns);
        let tail_started = std::time::Instant::now();
        // P's check (always on): no view page was sealed while step 4 ran
        // (the snapshot would miss its aliases).
        if aliased.is_some() && self.seals_created.load(std::sync::atomic::Ordering::Acquire) != seals_at_snapshot {
            tracing::error!("harvest: a page was sealed during step 4 (P's snapshot is not exact)");
            debug_assert!(false, "a page was sealed during step 4");
        }
        if !put_back.is_empty() {
            let mut f = self.forced.lock().unwrap_or_else(|e| e.into_inner());
            for &(t, _) in &put_back {
                *f.entry(t).or_insert(0) |= Src::RingFull.bit();
            }
            plan.counts.ring_full = put_back.len() as u64;
            plan.counts.sealed_put_back = sealed_puts;
            instr::by(By::Asked, Src::RingFull, put_back.len() as u64);
        }
        ring.lock().unwrap_or_else(|e| e.into_inner()).close(epoch);
        instr::plan(&plan.counts, plan.copies.len());
        // Tracked tiles that are not bound were never copied: they are
        // handed out here alone (for the subscribers). With helpers, what
        // the subscribers were handed before step 4 (the same filter on the
        // same tiles; step 4 adds only tiles with no dirty part).
        match early_out {
            Some(b) => {
                plan.parts = std::sync::Arc::unwrap_or_clone(b.parts);
                plan.runs = std::sync::Arc::unwrap_or_clone(b.runs);
            }
            None => {
                plan.parts = tiles.iter().filter(|&(&t, &m)| m != 0 && self.watched(t)).map(|(&t, &m)| TileParts { address: t, mask: m }).collect();
                plan.runs = runs_of(plan.parts.iter().map(|p| p.address));
            }
        }
        plan.seen = seen;
        // The scope check (`check`): a scoped harvest's picks, after its reads.
        if let super::scope::Want::Tiles(t) = &want {
            self.check_pick(epoch, crate::frame::current(), &t.ranges, &tiles, os);
        }
        crate::budget::add_since(crate::budget::Counter::RvTailNs, tail_started);
        plan
    }

    /// Step 4's sealed check: whether `tile` shows a page sealed for another
    /// tile. With P's snapshot (`aliased`), a lookup; without, one physical
    /// take for this tile, as before.
    fn sealed_elsewhere(&self, tile: u64, aliased: Option<&std::collections::HashSet<usize>>) -> bool {
        match aliased {
            Some(set) => set.contains(&(tile as usize)),
            None => {
                SEALED.load(std::sync::atomic::Ordering::Relaxed) != 0
                    && self.physical_at(At::HarvestTile).sealed_tile_at(tile as usize).is_some_and(|a| a as u64 != tile)
            }
        }
    }

    /// Step 4 for one plain tile on a lane (2.8g): as the worker's visit of
    /// a tile that is not a card tile (one ring piece for its dirty parts,
    /// whole or not at all). A tile that is a card tile now is handed back
    /// (`late`) for the worker, untouched.
    #[allow(clippy::too_many_arguments)]
    fn plain_tile<R: FnMut() -> bool>(
        &self,
        tile: u64,
        mask: u16,
        checked: bool,
        aliased: Option<&std::collections::HashSet<usize>>,
        reader: &dyn SharedRead,
        mem: &SharedRing,
        ring: &Mutex<Ring>,
        room: &Mutex<R>,
        out: &mut LaneOut,
    ) {
        let Some(mirror) = self.bound_mirror(tile) else { return };
        if self.sealed_elsewhere(tile, aliased) {
            out.tiles += 1;
            instr::add(instr::N::SealedPutBack, 1);
            out.put_back.push((tile, mask));
            out.sealed += 1;
            return;
        }
        if self.card.lock(tile, At::HarvestTile).contains_key(&tile) {
            out.late.push((tile, mask));
            return;
        }
        out.tiles += 1;
        let runs = part_runs(mask);
        let total: u64 = runs.iter().map(|(p0, p1)| (p1 - p0) * PAGE).sum();
        let at = loop {
            if let Some(at) = ring.lock().unwrap_or_else(|e| e.into_inner()).alloc(total) {
                out.bytes += total;
                break Some(at);
            }
            if !(room.lock().unwrap_or_else(|e| e.into_inner()))() {
                break None;
            }
        };
        let Some(mut at) = at else {
            out.put_back.push((tile, mask));
            return;
        };
        for (p0, p1) in runs {
            let len = (p1 - p0) * PAGE;
            // SAFETY: the piece was handed to this lane by the allocator above.
            reader.read((tile + p0 * PAGE) as usize, unsafe { mem.piece(at, len) }, checked);
            out.copies.push(SyncCopy { ring: at, mirror: mirror + p0 * PAGE, len });
            at += len;
        }
        if mask != 0 {
            out.touched.push(tile);
        }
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
        os: &mut Rd<'_, impl Os>,
        memory: &mut dyn RingMemory,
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

/// Plain tiles a lane takes off the cursor at a time (2.8g).
const LANE_CHUNK: usize = 4;

/// What a lane of step 4 did (2.8g; merged into the plan by the worker).
#[derive(Default)]
struct LaneOut {
    copies: Vec<SyncCopy>,
    bytes: u64,
    tiles: u64,
    touched: Vec<u64>,
    put_back: Vec<(u64, u16)>,
    /// Of `put_back`: sealed for another tile (not ring room).
    sealed: u64,
    /// Tiles found to be card tiles: the worker's.
    late: Vec<(u64, u16)>,
    ns: u64,
}

/// Step 4's reads of title memory: the platform's own, or with lanes the
/// shared reader (the worker's too, so that no `&mut` of the platform is
/// held while lanes read through it).
pub(crate) enum Rd<'a, O> {
    Own(&'a mut O),
    Shared(&'a dyn SharedRead),
}

impl<O: Os> Rd<'_, O> {
    fn read(&mut self, at: usize, dst: &mut [u8], checked: bool) -> bool {
        match self {
            Rd::Own(o) => o.read(at, dst, checked),
            Rd::Shared(r) => r.read(at, dst, checked),
        }
    }
}

/// A harvest's dirty runs and parts, handed to the subscribers beside step 4
/// ([`Spine::harvest_beside`]).
#[derive(Clone, Debug, Default)]
pub(crate) struct Beside {
    pub runs: std::sync::Arc<Vec<PageRun>>,
    pub parts: std::sync::Arc<Vec<TileParts>>,
    pub seen: std::sync::Arc<Vec<TileParts>>,
}

/// What a landing's bytes are ([`Spine::land_as`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Landed {
    /// Card results of a declared written range, read back from the mirror:
    /// stored only where "last sent" tells them from stale bytes.
    Written,
    /// The result of a title copy into memory no mirrored buffer covers.
    CopyDest,
}

/// What the landing of a compare's out buffer did
/// ([`Spine::land_compared`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Compared {
    pub decoded: compare::Decoded,
    pub landing: Landing,
}

/// What one landing did, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Landing {
    /// Stored into title memory.
    pub stored: u64,
    /// Of a written entry, not stored: on tiles with no "last sent".
    pub no_sent: u64,
    /// Of a written entry, not stored: on tiles a later harvest sent whole.
    pub whole_undo: u64,
}

/// Undoes what harvest `epoch` changed in the "last sent" of card tile
/// `tile` (from its undo log), as if the harvest had not visited it.
/// How many values two sorted, deduplicated lists share.
fn sorted_common(a: &[u64], b: &[u64]) -> u64 {
    let (mut i, mut j, mut n) = (0, 0, 0u64);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                n += 1;
                i += 1;
                j += 1;
            }
        }
    }
    n
}

fn undo_epoch(card: &mut HashMap<u64, CardTile>, tile: u64, epoch: u64) {
    let Some(ct) = card.get_mut(&tile) else { return };
    // (Merge mode: a base tile's acks wait again; a first fill that never ran leaves no base.)
    merge::unsend(ct, epoch);
    while ct.undo.last().is_some_and(|u| u.epoch == epoch) {
        let u = ct.undo.pop().expect("checked");
        match (&mut ct.sent, u.whole) {
            (_, true) => {
                // (The whole send never ran: the slot it would have filled
                // holds nothing to compare against.)
                ct.sent = None;
                ct.place.forget();
            }
            (Some(sent), false) => {
                for (at, old) in u.runs() {
                    sent[at..at + old.len()].copy_from_slice(old);
                }
            }
            (None, false) => {}
        }
    }
}

/// The harvest's scatter records, by mirror window.
#[derive(Default)]
struct ScatterBufs {
    /// By window number (mirror offset / 1 GiB).
    windows: Vec<WindowBuf>,
    /// The windows with records in this harvest.
    active: Vec<usize>,
    /// Ring pieces of the long runs of the tile being visited.
    long: Vec<u64>,
    /// Merge mode: the harvest's ack records, the tiles they are for (title tile, mirror tile) and the ring
    /// bytes promised for them.
    acks: Vec<merge::AckRecord>,
    ack_tiles: Vec<(u64, u64)>,
    ack_reserved: u64,
    /// Merge mode: ring bytes promised for the merges' entries.
    merge_reserved: u64,
}

#[derive(Default)]
struct WindowBuf {
    records: Vec<super::scatter::Record>,
    /// Ring bytes promised for the records so far.
    reserved: u64,
    /// Title bytes the records carry (their runs' lengths: what
    /// [`Plan::bytes`] counts for them).
    bytes: u64,
    /// The tiles whose records these are (title tile, mirror tile).
    tiles: Vec<(u64, u64)>,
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

/// [`Spine::forget_sent`] of one tile; whether it had a "last sent" that went.
fn forget_tile(dir: &Directory, s: &mut CardTile, gone: bool) -> bool {
    if s.label == Label::Sealed && !gone {
        return false;
    }
    if gone {
        Spine::unseal_gone(dir, s);
    }
    let had = s.sent.is_some() || s.base;
    s.sent = None;
    s.undo.clear();
    s.place.forget();
    // (Merge mode: no base either; the tile goes up whole and its slot is filled again.)
    s.base = false;
    s.acks.clear();
    s.moved += 1;
    had
}

/// Buffers [`Spine::land_tile`] reuses from tile to tile.
#[derive(Default)]
struct LandScratch {
    then: Vec<u8>,
    later: Vec<bool>,
    /// The slim path's (2.8l).
    slim: slim::Packed,
    /// Merge mode: the base landing's buffers, and what it asks of the caller for the tile in hand
    /// (taken once its shard is let go).
    merge: merge::Scratch,
    did: merge::BaseLanded,
}

/// Card tiles the review's candidates missed, since the start (the cross-check; must stay 0; tests read it).
pub(crate) static CARD_SCAN_MISSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Writes the quiet chunks' safety net found (`quiet`; must stay 0; tests read it).
pub(crate) static QUIET_MISSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The runs `[s, e)` of set bits in tiles `[from, to)` of the bitmap whose word `w` (tiles
/// `[64 w, 64 w + 64)`) is `word(w)`, rising; each word is read once a boundary it holds (the review's
/// word walk: the tile-by-tile walk's runs, 64 tiles a step).
pub(crate) fn set_runs(from: u64, to: u64, word: impl Fn(usize) -> u64, mut run: impl FnMut(u64, u64)) {
    let above = |b: u64| if b >= 64 { 0 } else { u64::MAX << b };
    let mut t = from;
    while t < to {
        // The first set bit at or after `t`.
        let mut w = t / 64;
        let mut bits = word(w as usize) & above(t % 64);
        while bits == 0 {
            w += 1;
            if w * 64 >= to {
                return;
            }
            bits = word(w as usize);
        }
        let s = w * 64 + u64::from(bits.trailing_zeros());
        if s >= to {
            return;
        }
        // The first clear bit after it.
        let mut w = s / 64;
        let mut gaps = !word(w as usize) & above(s % 64);
        let e = loop {
            if gaps != 0 {
                break (w * 64 + u64::from(gaps.trailing_zeros())).min(to);
            }
            w += 1;
            if w * 64 >= to {
                break to;
            }
            gaps = !word(w as usize);
        };
        run(s, e);
        t = e;
    }
}

/// The review's levers (2026-12-03, `docs/phase2-digest.md` section 63): on by default since the confirming pair (the
/// PM's decision); each off with its own setting `=0`, all three with `VICTORY_REVIEW_LEVERS=0` (a lever's own setting
/// wins). Read once.
pub(crate) mod levers {
    fn read(name: &str) -> bool {
        let set = |n: &str| std::env::var(n).ok().map(|v| v.trim() != "0");
        set(name).or_else(|| set("VICTORY_REVIEW_LEVERS")).unwrap_or(true)
    }

    #[cfg(test)]
    std::thread_local! {
        /// A test's choice for all three on this thread (None: the settings).
        pub(crate) static TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }

    macro_rules! lever {
        ($f:ident, $name:literal) => {
            pub(crate) fn $f() -> bool {
                #[cfg(test)]
                if let Some(v) = TEST.with(|c| c.get()) {
                    return v;
                }
                static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                *ON.get_or_init(|| read($name))
            }
        };
    }

    // Step 1's walk a word at a time.
    lever!(watch_words, "VICTORY_WATCH_WORDS");
    // The card tiles to look at for a visit kept as they change, not found by a walk of every card tile.
    lever!(card_candidates, "VICTORY_CARD_CANDIDATES");
    // Step 2's guards, one protect call per run of adjacent addresses.
    lever!(guard_runs, "VICTORY_GUARD_RUNS");
    // The labels: seal tries that fail on an alias back off (not one of the three; on by default since its
    // pair, digest 63: worker −2.5 ms; `VICTORY_LABEL_BACKOFF=0` for the path before).
    pub(crate) fn label_backoff() -> bool {
        #[cfg(test)]
        if let Some(v) = TEST_LABEL.with(|c| c.get()) {
            return v;
        }
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("VICTORY_LABEL_BACKOFF").map_or(true, |v| v.trim() != "0"))
    }

    #[cfg(test)]
    std::thread_local! {
        /// A test's choice of [`label_backoff`] on this thread (None: the setting).
        pub(crate) static TEST_LABEL: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }
}

/// A card-written tile: "last sent", and what harvests changed in it since
/// the oldest landing still to come ([`Spine::land`]).
#[derive(Default)]
struct CardTile {
    sent: Option<Box<[u8]>>,
    undo: Vec<Undo>,
    /// Instruments (2.8b, the "both" set): what the title did to its parts.
    both: Both,
    /// Its slot of the compare's reference `R`, and whether a whole send
    /// filled it ([`TileRef`]). Not ready whenever `sent` is none.
    place: TileRef,
    /// Its label (2.8d, [`seal`]): sealed tiles are not read back.
    label: Label,
    /// The newest harvest sent before its last fetch (0: never fetched):
    /// landings of older harvests' readbacks skip it.
    fetched: u64,
    /// The harvest of its last seal attempt (0: none; [`seal`]).
    tried: u32,
    /// The mirror tile whose sealed bit its seal set ([`Directory::set_sealed`];
    /// 2.8h): cleared there when it stops being sealed, whatever the mirror
    /// place of its address is by then.
    sealed_bit: Option<u64>,
    /// Merge mode ([`merge`]): its slot of the reference is its **base**, and `sent` is none for good.
    base: bool,
    /// Merge mode: what landings took from the card here that the finds still to land have not seen in
    /// the base ([`merge::Ack`]).
    acks: Vec<merge::Ack>,
    /// Merge mode: the harvest that last sent anything of it (its parts, its acks, its first fill).
    visited: u64,
    /// Merge mode's audit: goes up whenever anything is done to the tile or about to be looked for on it
    /// (a visit, a fill, a find over it, a landing, a forget, a seal, a fetch); and the audit that last
    /// picked it.
    moved: u64,
    audited: u64,
    /// Merge mode's audit: its audits that found nothing off, and those that found bytes off.
    audits: (u32, u32),
    /// Merge mode: the blocks the last find that found any here found (the next find's size).
    found_last: u16,
    /// Seal tries in a row that failed because its page is shown at another mirror tile (the label
    /// back-off, [`levers::label_backoff`]).
    alias_fails: u8,
}

/// Per 4 KiB part of a card tile, the harvest (the spine's count of them,
/// from 1; 0: never) that last found it **dirty** by the title's hand (write
/// watching, or a view guard, which reports all 16 parts; a forced tile's
/// parts do not count unless the title dirtied them too, and a tile taken
/// whole because write watching failed for it never counts) and that last found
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

/// A harvest (`epoch`) changed "last sent" in one visit of the tile: the
/// bytes before, of every run it sent, in one allocation. `whole`: the tile
/// went up whole with no "last sent" before (no runs).
struct Undo {
    epoch: u64,
    whole: bool,
    /// Run after run: its offset in the tile and its length less one (two
    /// little-endian `u16`s), then the bytes "last sent" held there.
    old: Vec<u8>,
}

impl Undo {
    /// An empty entry with room for `runs` (offset, end) of one tile.
    fn new(epoch: u64, runs: &[(usize, usize)]) -> Undo {
        let bytes: usize = runs.iter().map(|&(a, b)| 4 + b - a).sum();
        Undo { epoch, whole: false, old: Vec::with_capacity(bytes) }
    }

    fn whole(epoch: u64) -> Undo {
        Undo { epoch, whole: true, old: Vec::new() }
    }

    /// Notes that the run at `at` held `old` (1 to 65,536 bytes of one tile).
    fn push(&mut self, at: usize, old: &[u8]) {
        debug_assert!(!old.is_empty() && at + old.len() <= TILE as usize);
        self.old.extend_from_slice(&(at as u16).to_le_bytes());
        self.old.extend_from_slice(&((old.len() - 1) as u16).to_le_bytes());
        self.old.extend_from_slice(old);
    }

    /// The runs: offset in the tile and the bytes before.
    fn runs(&self) -> impl Iterator<Item = (usize, &[u8])> {
        let mut rest = &self.old[..];
        std::iter::from_fn(move || {
            if rest.is_empty() {
                return None;
            }
            let at = usize::from(u16::from_le_bytes([rest[0], rest[1]]));
            let len = usize::from(u16::from_le_bytes([rest[2], rest[3]])) + 1;
            let old = &rest[4..4 + len];
            rest = &rest[4 + len..];
            Some((at, old))
        })
    }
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

    #[test]
    fn the_word_walk_finds_the_tile_walks_runs() {
        let mut seed = 0x77_u64;
        let mut rnd = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for round in 0..2000 {
            let words: Vec<u64> = (0..1 + rnd(6))
                .map(|_| match rnd(5) {
                    0 => 0,
                    1 => u64::MAX,
                    2 => u64::MAX << rnd(64),
                    3 => u64::MAX >> rnd(64),
                    _ => rnd(u64::MAX) ^ (rnd(u64::MAX) << 31),
                })
                .collect();
            let n = words.len() as u64 * 64;
            let bit = |t: u64| words.get((t / 64) as usize).is_some_and(|w| w >> (t % 64) & 1 == 1);
            let (from, to) = (rnd(n + 8), rnd(n + 72));
            let mut want = Vec::new();
            let mut t = from;
            while t < to {
                if !bit(t) {
                    t += 1;
                    continue;
                }
                let s = t;
                while t < to && bit(t) {
                    t += 1;
                }
                want.push((s, t));
            }
            let mut got = Vec::new();
            set_runs(from, to, |w| words.get(w).copied().unwrap_or(0), |s, e| got.push((s, e)));
            assert_eq!(got, want, "round {round}: words {words:x?} from {from} to {to}");
        }
    }

    /// Title memory as a map of tiles, with write watching and protection.
    #[derive(Default)]
    pub(crate) struct FakeOs {
        pub mem: HashMap<u64, Vec<u8>>,
        pub watched: HashSet<u64>,
        pub readonly: HashSet<usize>,
        /// Ranges write watching fails for (mapped memory).
        pub unwatchable: Vec<(u64, u64)>,
        /// A read of this tile panics (a harvest that dies half way).
        pub panic_read: Option<u64>,
        /// Sealed tiles (no-access): a read or a title write there panics.
        pub noaccess: HashSet<u64>,
        /// Reads from several threads (step 4's lanes, 2.8g): a test of the
        /// lanes turns it on (off: the harvest takes no lanes).
        pub shared: bool,
        /// Tiles of quiet chunks (read-only, `quiet`): a title write must wake its chunk first (the test plays
        /// the fault handler).
        pub quiet_ro: HashSet<u64>,
    }

    impl FakeOs {
        pub fn write(&mut self, at: u64, bytes: &[u8]) {
            assert!(!self.noaccess.contains(&(at / TILE * TILE)), "a title write to a sealed tile at {at:#x} (fetch first)");
            assert!(!self.quiet_ro.contains(&(at / TILE * TILE)), "a title write to a quiet chunk at {at:#x} (wake first)");
            for (i, b) in bytes.iter().enumerate() {
                let a = at + i as u64;
                self.mem.entry(a / TILE * TILE).or_insert_with(|| vec![0; TILE as usize])[(a % TILE) as usize] = *b;
                self.watched.insert(a / PAGE * PAGE);
            }
        }
    }

    impl Protect for FakeOs {
        fn noaccess(&mut self, at: usize, _len: usize) -> bool {
            self.readonly.remove(&at);
            self.noaccess.insert(at as u64);
            true
        }
        fn protect(&mut self, at: usize, len: usize, readonly: bool) -> bool {
            // (A range of tiles, as the guard runs ask.)
            for at in (at..at + len.max(TILE as usize)).step_by(TILE as usize) {
                self.noaccess.remove(&(at as u64));
                if readonly {
                    self.readonly.insert(at);
                } else {
                    self.readonly.remove(&at);
                    self.quiet_ro.remove(&(at as u64));
                }
            }
            true
        }
    }

    impl Os for FakeOs {
        fn written(&mut self, at: usize, len: usize) -> Option<bool> {
            let (a, b) = (at as u64, (at + len) as u64);
            Some(self.watched.iter().any(|p| (a..b).contains(p)))
        }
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
        fn seal_private(&mut self, at: usize, _len: usize) -> PrivateSeal {
            let t = at as u64;
            if self.watched.iter().any(|&p| p / TILE * TILE == t) {
                return PrivateSeal::Dirty;
            }
            self.noaccess.insert(t);
            PrivateSeal::Sealed
        }
        fn unseal_private(&mut self, at: usize, len: usize) -> bool {
            self.noaccess.remove(&(at as u64));
            for t in (at as u64..(at + len) as u64).step_by(TILE as usize) {
                self.quiet_ro.remove(&t);
            }
            true
        }
        fn quiet_private(&mut self, at: usize, len: usize) -> PrivateSeal {
            let (a, b) = (at as u64, (at + len) as u64);
            if self.watched.iter().any(|p| (a..b).contains(p)) {
                return PrivateSeal::Dirty;
            }
            for t in (a..b).step_by(TILE as usize) {
                self.quiet_ro.insert(t);
            }
            PrivateSeal::Sealed
        }
        fn read(&mut self, at: usize, dst: &mut [u8], _checked: bool) -> bool {
            assert!(self.panic_read != Some(at as u64 / TILE * TILE), "the test's read fault");
            assert!(!self.noaccess.contains(&(at as u64 / TILE * TILE)), "a read of a sealed (no-access) tile at {at:#x}");
            for (i, d) in dst.iter_mut().enumerate() {
                let a = at as u64 + i as u64;
                *d = self.mem.get(&(a / TILE * TILE)).map_or(0, |t| t[(a % TILE) as usize]);
            }
            true
        }
        fn shared_read(&self) -> Option<&dyn SharedRead> {
            self.shared.then_some(self as &dyn SharedRead)
        }
    }

    impl SharedRead for FakeOs {
        fn read(&self, at: usize, dst: &mut [u8], _checked: bool) -> bool {
            assert!(self.panic_read != Some(at as u64 / TILE * TILE), "the test's read fault");
            assert!(!self.noaccess.contains(&(at as u64 / TILE * TILE)), "a read of a sealed (no-access) tile at {at:#x}");
            for (i, d) in dst.iter_mut().enumerate() {
                let a = at as u64 + i as u64;
                *d = self.mem.get(&(a / TILE * TILE)).map_or(0, |t| t[(a % TILE) as usize]);
            }
            true
        }
    }

    /// The mirror as bytes, with the plan applied as the sync list would:
    /// the copies, then the scatter records (each loads its dword, replaces
    /// the bytes its mask names and stores it, as the shader does).
    pub(crate) fn apply(mirror: &mut [u8], ring: &[u8], plan: &Plan) {
        for c in &plan.copies {
            mirror[c.mirror as usize..(c.mirror + c.len) as usize]
                .copy_from_slice(&ring[c.ring as usize..(c.ring + c.len) as usize]);
        }
        for (at, mask, data) in records_of(ring, plan) {
            let at = at as usize;
            let old = u32::from_le_bytes(mirror[at..at + 4].try_into().unwrap());
            mirror[at..at + 4].copy_from_slice(&super::super::scatter::merge(old, mask, data).to_le_bytes());
        }
    }

    /// The plan's scatter records as the card reads them from the ring:
    /// (mirror byte of the dword, byte mask, data). One record a dword.
    fn records_of(ring: &[u8], plan: &Plan) -> Vec<(u64, u8, u32)> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for p in &plan.scatter {
            assert!(p.window.is_multiple_of(super::super::scatter::WINDOW) && p.ring.is_multiple_of(16) && p.count != 0);
            for k in 0..u64::from(p.count) {
                let r = &ring[(p.ring + 8 * k) as usize..][..8];
                let (key, data) = (u32::from_le_bytes(r[..4].try_into().unwrap()), u32::from_le_bytes(r[4..].try_into().unwrap()));
                let at = p.window + u64::from(key & 0x0FFF_FFFF) * 4;
                assert!(key >> 28 != 0, "a record with no byte");
                assert!(seen.insert(at), "two records for the dword at mirror {at:#x}");
                out.push((at, (key >> 28) as u8, data));
            }
        }
        out
    }

    /// A mirror of any size, kept by tile (for windows past the first).
    #[derive(Default)]
    struct Sparse(HashMap<u64, Vec<u8>>);

    impl Sparse {
        fn byte(&mut self, at: u64) -> &mut u8 {
            &mut self.0.entry(at / TILE).or_insert_with(|| vec![0; TILE as usize])[(at % TILE) as usize]
        }

        fn get(&mut self, at: u64, len: u64) -> Vec<u8> {
            (at..at + len).map(|a| *self.byte(a)).collect()
        }

        fn set(&mut self, at: u64, bytes: &[u8]) {
            for (i, b) in bytes.iter().enumerate() {
                *self.byte(at + i as u64) = *b;
            }
        }

        /// [`apply`], for this mirror.
        fn apply(&mut self, ring: &[u8], plan: &Plan) {
            for c in &plan.copies {
                self.set(c.mirror, &ring[c.ring as usize..(c.ring + c.len) as usize]);
            }
            for (at, mask, data) in records_of(ring, plan) {
                let old = u32::from_le_bytes(self.get(at, 4).try_into().unwrap());
                self.set(at, &super::super::scatter::merge(old, mask, data).to_le_bytes());
            }
        }
    }

    pub(crate) fn setup() -> (Spine, FakeOs, Mutex<Ring>, Vec<u8>) {
        setup_in(false)
    }

    /// [`setup`], with the scatter pass's records on or off.
    pub(crate) fn setup_in(scatter: bool) -> (Spine, FakeOs, Mutex<Ring>, Vec<u8>) {
        let s = Spine::new(64 * TILE);
        s.set_scatter(scatter);
        (s, FakeOs::default(), Mutex::new(Ring::new(32 * TILE)), vec![0; 32 * TILE as usize])
    }

    /// A write-watched region of `tiles` tiles at `base` in `s`, every tile
    /// bound (for tests outside this module; the region is the spine's first).
    pub(crate) fn watched_and_bound(s: &Spine, base: u64, tiles: u64) {
        s.dir.add(base, tiles * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, tiles);
    }

    /// Whether a plan sends nothing, by copy or by record.
    pub(crate) fn nothing(p: &Plan) -> bool {
        p.copies.is_empty() && p.scatter.is_empty() && p.merges.is_empty() && p.acks.is_none()
    }

    /// The card lock's takes and releases of every main path (2.8i), as
    /// `7451a8d` + 2.8h make them: written against the code before S, so
    /// S at one shard (`VICTORY_CARD_SHARDS` unset or 1) is held to it.
    /// Step 4: one take for the scan, then one a visited tile; a whole
    /// entry's landing: one over its range; a compare set: one a tile with
    /// the small fixes, one a block without; the readback step's split,
    /// declarations, forgets, put-backs and gauges: one a call. With shards
    /// (any N): never two takes without a release between them.
    pub(crate) fn card_trace(s: &Spine, small: bool) -> Vec<(&'static str, Vec<(At, At, bool)>)> {
        use super::super::held::{trace_begin, trace_end};
        s.set_card_lock(s.card_lock() & !card_lock::SMALL | if small { card_lock::SMALL } else { 0 });
        let (mut os, ring, mut mem) = (FakeOs::default(), Mutex::new(Ring::new(32 * TILE)), vec![0u8; 32 * TILE as usize]);
        let mut card = FakeCard::new();
        s.set_compare(64 * TILE, compare::CAP_MAX);
        let base = 0x100_0000u64;
        s.dir.add(base, 40 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 40);
        let mut out = Vec::new();
        let card_only = |t: Vec<(At, At, bool)>| t.into_iter().filter(|x| x.0 == At::Card).collect::<Vec<_>>();
        let mut step = |name: &'static str, f: &mut dyn FnMut()| {
            trace_begin();
            f();
            out.push((name, card_only(trace_end())));
        };
        step("card_writes", &mut || s.card_writes(base, 24 * TILE));
        step("card_written", &mut || assert!(s.card_written(base + 20 * TILE, 8 * TILE)));
        for k in 30..34 {
            os.write(base + k * TILE + 8, &[1, 2, 3]);
        }
        let mut tiles = 0;
        step("harvest", &mut || {
            let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
            tiles = p.tiles;
            card.apply(&mem, &p);
        });
        ring.lock().unwrap().landed(1);
        assert_eq!(tiles, 28, "24 card tiles whole, 4 written plain tiles");
        // The card writes; the readback of harvest 2 (split, then landed).
        for (k, off) in [(0u64, 64u64), (3, 64), (3, 5000), (17, 64), (18, 64), (23, 64)] {
            let m = (k * TILE + off) as usize;
            card.mirror[m..m + 8].copy_from_slice(&[9; 8]);
        }
        let mut back = None;
        step("compare_split", &mut || back = Some(card.read_back(s, 2, base, 24 * TILE)));
        let back = back.unwrap();
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        ring.lock().unwrap().landed(2);
        let landing = |s: &Spine, os: &mut FakeOs, whole: bool| {
            if whole {
                for (a, bytes) in &back.whole {
                    s.land(*a, bytes, 1, |a, b| os.write(a, b));
                }
            } else if let Some((set, o)) = &back.set {
                s.land_compared(set, o, 1, |a, b, _| os.write(a, b)).unwrap();
            }
        };
        step("land whole", &mut || landing(s, &mut os, true));
        step("land compared", &mut || landing(s, &mut os, false));
        step("one whole entry", &mut || {
            let bytes = vec![7u8; (20 * TILE) as usize];
            s.land(base + 2 * TILE + 5, &bytes, 2, |a, b| os.write(a, b));
        });
        step("forget_sent", &mut || s.forget_sent(base + 30 * TILE, 4 * TILE, Src::Other));
        step("put_back", &mut || s.put_back(&Plan { epoch: 2, touched: vec![base, base + 17 * TILE], ..Plan::default() }));
        step("sync_unsent", &mut || s.sync_unsent(2));
        step("card_tiles", &mut || assert_eq!(s.card_tiles(), 24));
        step("readback_counts", &mut || {
            s.readback_counts(&[(base, 24 * TILE)]);
        });
        out
    }

    #[test]
    fn the_card_lock_is_taken_where_it_was_before_shards() {
        // (Today's lock pattern: the review's levers off, whatever the settings.)
        levers::TEST.with(|c| c.set(Some(false)));
        for small in [false, true] {
            let s = Spine::new(64 * TILE);
            s.set_card_shards(1, cards::GROUP_SHIFT);
            let t = card_trace(&s, small);
            let pair = |at: At| vec![(At::Card, at, true), (At::Card, at, false)];
            let pairs = |at: At, n: usize| pair(at).into_iter().cycle().take(2 * n).collect::<Vec<_>>();
            let get = |name: &str| t.iter().find(|x| x.0 == name).unwrap().1.clone();
            assert_eq!(get("card_writes"), pair(At::Declare));
            assert_eq!(get("card_written"), pair(At::Declare));
            let mut h = pair(At::HarvestScan);
            h.extend(pairs(At::HarvestTile, 28));
            assert_eq!(get("harvest"), h, "small {small}");
            assert_eq!(get("compare_split"), pair(At::CompareSplit));
            // (The compare's tiles have ready slots from harvest 1's whole sends.)
            assert_eq!(get("land whole"), Vec::new(), "every tile compared");
            let blocks = get("land compared").len() / 2;
            assert_eq!(get("land compared"), pairs(At::Land, blocks));
            assert_eq!(blocks, if small { 5 } else { 6 }, "five tiles, six blocks: one take a tile or a block, small {small}");
            assert_eq!(get("one whole entry"), pair(At::Land));
            assert_eq!(get("forget_sent"), pair(At::Forget));
            assert_eq!(get("put_back"), pair(At::PutBack));
            assert_eq!(get("sync_unsent"), pair(At::PutBack));
            assert_eq!(get("card_tiles"), pair(At::Gauges));
            assert_eq!(get("readback_counts"), pair(At::Gauges));
        }
    }

    /// S (2.8i) at N in {4, 64}, groups of 16 tiles and of one: the same
    /// paths never hold two shards at once; whole-map and range work take
    /// each shard it needs once; a whole entry walks its tiles descending
    /// (its takes go down the shards).
    #[test]
    fn with_shards_no_path_holds_two_and_landings_walk_down() {
        // (Today's lock pattern: the review's levers off, whatever the settings.)
        levers::TEST.with(|c| c.set(Some(false)));
        for (n, shift) in [(4, 0), (4, cards::GROUP_SHIFT), (64, 0), (64, cards::GROUP_SHIFT)] {
            for small in [false, true] {
                let s = Spine::new(64 * TILE);
                s.set_card_shards(n, shift);
                let t = card_trace(&s, small);
                for (name, tr) in &t {
                    let mut held = 0i32;
                    for x in tr {
                        held += if x.2 { 1 } else { -1 };
                        assert!((0..=1).contains(&held), "{name}: two shards held at once, N {n} shift {shift}: {tr:?}");
                    }
                    assert_eq!(held, 0, "{name}: a shard left held");
                }
                let get = |name: &str| t.iter().find(|x| x.0 == name).unwrap().1.len() / 2;
                // 24 card tiles from tile 256 (groups of one: a shard
                // change at every tile; of 16: groups 16 and 17).
                assert_eq!(get("card_tiles"), n, "N {n}");
                assert_eq!(get("card_writes"), if shift == 0 { 24 } else { 2 });
                assert_eq!(get("harvest"), n + 28, "the scan shard by shard, a tile at a time");
                assert_eq!(get("put_back"), 2, "two tiles in two shards");
            }
        }
        // The whole entry's takes, as tiles: descending.
        let s = Spine::new(64 * TILE);
        s.set_card_shards(64, 0);
        let base = 0x100_0000u64;
        s.dir.add(base, 8 * TILE, RegionKind::Watched).unwrap();
        s.card_writes(base, 8 * TILE);
        let mut seen = Vec::new();
        s.land_as(Landed::CopyDest, base + 100, &vec![1u8; (6 * TILE) as usize], 0, |a, _| seen.push(a / TILE));
        let mut down = seen.clone();
        down.sort_unstable_by(|a, b| b.cmp(a));
        down.dedup();
        assert_eq!(seen, down, "tiles landed descending");
        assert_eq!(seen.len(), 7);
    }

    /// 2.8h A2: a compare set landed tile by tile (one take a tile, one
    /// undo replay over the tile's blocks) stores exactly what the landing
    /// block by block stores, and leaves "last sent" and the undo logs the
    /// same, over random tiles (no "last sent", undo logs of runs and whole
    /// sends above and below `after`, sealed, fetched since, freed) and
    /// random blocks (duplicates included).
    /// Merge mode's sizing by key: each key keeps its own last two counts; a new key does not
    /// drop the others (the map is emptied only past 65,536 keys); a set with no key records nothing.
    #[test]
    fn finds_of_different_ranges_keep_their_own_counts() {
        let s = Spine::new(64 * TILE);
        let set = |key| compare::Set { key, ..compare::Set::default() };
        s.found_for_key(&set(1), 10);
        s.found_for_key(&set(2), 20);
        s.found_for_key(&set(1), 30);
        s.found_for_key(&set(0), 99);
        let m = s.found_by_key.lock().unwrap();
        assert_eq!((m.get(&1), m.get(&2), m.get(&0)), (Some(&(10, 30)), Some(&(20, 20)), None));
    }

    #[test]
    fn a_compare_set_landed_tile_by_tile_stores_what_block_by_block_stores() {
        use std::collections::BTreeMap;
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let base = 0x100_0000u64;
        let (tiles, blocks_a_tile) = (6u64, TILE / compare::BLOCK);
        for round in 0..300 {
            let after = 10 + rnd(3);
            // One random state, given to both spines.
            let mut states = Vec::new();
            for k in 0..tiles {
                let kind = rnd(8);
                let sent: Vec<u8> = (0..TILE).map(|_| rnd(3) as u8).collect();
                let mut undo = Vec::new();
                for e in 0..rnd(4) {
                    let epoch = after - 1 + e + rnd(3);
                    if rnd(10) == 0 {
                        undo.push((epoch, None));
                    } else {
                        let mut runs = Vec::new();
                        let mut at = rnd(4096) as usize;
                        while at < TILE as usize && runs.len() < 6 {
                            let len = (1 + rnd(700) as usize).min(TILE as usize - at);
                            runs.push((at, (0..len).map(|_| rnd(3) as u8).collect::<Vec<u8>>()));
                            at += len + rnd(9000) as usize;
                        }
                        undo.push((epoch, Some(runs)));
                    }
                }
                states.push((k, kind, sent, undo));
            }
            let make = |small: bool| {
                let s = Spine::new(64 * TILE);
                s.set_card_lock(if small { card_lock::SMALL } else { 0 });
                s.dir.add(base, (tiles - 1) * TILE, RegionKind::Watched).unwrap();
                for (k, kind, sent, undo) in &states {
                    let mut c = s.card.lock(base + k * TILE, At::Test);
                    let ct = c.entry(base + k * TILE).or_default();
                    if *kind != 0 {
                        ct.sent = Some(sent.clone().into_boxed_slice());
                    }
                    match kind {
                        1 => ct.label = Label::Sealed,
                        2 => ct.fetched = after + 1,
                        _ => {}
                    }
                    for (epoch, runs) in undo {
                        ct.undo.push(match runs {
                            None => Undo::whole(*epoch),
                            Some(runs) => {
                                let mut u = Undo::new(*epoch, &[]);
                                for (at, old) in runs {
                                    u.push(*at, old);
                                }
                                u
                            }
                        });
                    }
                }
                s
            };
            // Random blocks, in a random order, some named twice; bytes near "last sent".
            let mut found: Vec<(u64, Vec<u8>)> = Vec::new();
            for _ in 0..rnd(40) {
                let (k, b) = (rnd(tiles), rnd(blocks_a_tile));
                let at = base + k * TILE + b * compare::BLOCK;
                let off = (b * compare::BLOCK) as usize;
                let mut bytes = states[k as usize].2[off..off + compare::BLOCK as usize].to_vec();
                for _ in 0..rnd(6) {
                    let i = rnd(compare::BLOCK) as usize;
                    bytes[i] = rnd(4) as u8;
                }
                found.push((at, bytes));
                if rnd(8) == 0 {
                    let mut again = found.last().unwrap().1.clone();
                    again[rnd(compare::BLOCK) as usize] ^= 1;
                    found.push((at, again));
                }
            }
            let (one, two) = (make(false), make(true));
            let mut mem_one: BTreeMap<u64, u8> = BTreeMap::new();
            let mut l1 = Landing::default();
            for (a, b) in &found {
                let l = one.land_untimed(Landed::Written, *a, b, after, &mut |at, bytes: &[u8], _| {
                    for (i, &x) in bytes.iter().enumerate() {
                        mem_one.insert(at + i as u64, x);
                    }
                });
                l1.stored += l.stored;
                l1.no_sent += l.no_sent;
                l1.whole_undo += l.whole_undo;
            }
            let mut mem_two: BTreeMap<u64, u8> = BTreeMap::new();
            let mut refs: Vec<(u64, &[u8])> = found.iter().map(|(a, b)| (*a, &b[..])).collect();
            let l2 = two.land_blocks(&mut refs, after, &mut |at, bytes: &[u8], _| {
                for (i, &x) in bytes.iter().enumerate() {
                    mem_two.insert(at + i as u64, x);
                }
            });
            assert_eq!(mem_one, mem_two, "round {round}: the stores");
            assert_eq!((l1.stored, l1.no_sent, l1.whole_undo), (l2.stored, l2.no_sent, l2.whole_undo), "round {round}");
            for k in 0..tiles {
                let t = base + k * TILE;
                let (c1, c2) = (one.card.lock(t, At::Test), two.card.lock(t, At::Test));
                let (a, b) = (&c1[&t], &c2[&t]);
                assert_eq!(a.sent, b.sent, "round {round}, tile {k}: last sent");
                let undo = |x: &CardTile| x.undo.iter().map(|u| (u.epoch, u.whole, u.old.clone())).collect::<Vec<_>>();
                assert_eq!(undo(a), undo(b), "round {round}, tile {k}: undo");
            }
        }
    }

    /// 2.8b review: the worker survives a harvest that panics. One that
    /// dies after committing a tile's records must leave nothing behind:
    /// the next harvest sends only its own records (one a dword), and no
    /// ring room stays promised.
    #[test]
    fn a_harvest_that_panics_after_committing_records_leaves_nothing_for_the_next_one() {
        let (s, mut os, ring, mut mem) = setup_in(true);
        let mut mirror = vec![0u8; 64 * TILE as usize];
        let base = 0x100_0000u64;
        s.dir.add(base, 2 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 2);
        s.card_writes(base, 2 * TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        // The title stores into both tiles; the harvest commits the first
        // tile's record and dies reading the second.
        os.write(base + 8, &[1]);
        os.write(base + TILE + 8, &[2]);
        os.panic_read = Some(base + TILE);
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.harvest(2, &mut os, &ring, &mut mem, || false)));
        assert!(died.is_err(), "the harvest died");
        assert_ne!(ring.lock().unwrap_or_else(|e| e.into_inner()).promised(), 0, "it had promised ring room for its record");
        os.panic_read = None;
        // The title stores another value into the same dword.
        os.write(base + 8, &[3]);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(ring.lock().unwrap_or_else(|e| e.into_inner()).promised(), 0, "no promise outlives a harvest");
        // (`records_of` fails on two records for one dword.)
        let records = records_of(&mem, &p);
        assert_eq!(records.len(), 1, "only this harvest's record: {records:?}");
        assert_eq!((records[0].0, records[0].1, records[0].2 & 0xFF), (8, 1, 3), "the dword at 8, its first byte, the new value");
        assert!(p.copies.is_empty());
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[8], 3);
        // And the harvest after it starts clean too.
        assert!(nothing(&s.harvest(4, &mut os, &ring, &mut mem, || false)));
    }

    /// Runs a test with every run a copy, then with short runs as scatter
    /// records.
    fn both_modes(test: fn(bool)) {
        test(false);
        test(true);
    }

    /// How a test's spine sends and reads back: runs as copies or scatter
    /// records; card results read back whole or found by the card-side
    /// compare.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Mode {
        pub scatter: bool,
        pub compare: bool,
    }

    /// Runs a test in the four modes.
    pub(crate) fn all_modes(test: fn(Mode)) {
        for compare in [false, true] {
            for scatter in [false, true] {
                test(Mode { scatter, compare });
            }
        }
    }

    /// [`setup_in`], with the compare on or off (a reference of 64 slots).
    pub(crate) fn setup_mode(mode: Mode) -> (Spine, FakeOs, Mutex<Ring>, Vec<u8>) {
        let (s, os, ring, mem) = setup_in(mode.scatter);
        if mode.compare {
            s.set_compare(64 * TILE, compare::CAP_MAX);
        }
        (s, os, ring, mem)
    }

    /// The card: the mirror (64 tiles), the compare's reference `R` (64
    /// slots) and its slot tables. `R` takes our writes as the sync list
    /// makes them (the second copies; the records, through the tables, each
    /// merged into `R`'s own dword); a compare reports the blocks where
    /// mirror and `R` differ and sets `R` to the mirror there
    /// (`compare::model`).
    pub(crate) struct FakeCard {
        pub mirror: Vec<u8>,
        pub twin: Vec<u8>,
        /// Mirror tile number → slot.
        pub tables: HashMap<u64, u32>,
        /// Merge mode: the find's marks, by (slot, block).
        pub marks: HashMap<(u32, u32), u64>,
    }

    /// A landing's store into the test's title memory that can also read it (merge mode's landing does).
    pub(crate) struct OsStore<'a>(pub &'a mut FakeOs);

    impl Store for OsStore<'_> {
        fn run(&mut self, at: u64, bytes: &[u8], _whole: bool) {
            self.0.write(at, bytes);
        }
        fn read(&mut self, at: u64, dst: &mut [u8]) -> bool {
            Os::read(self.0, at as usize, dst, false)
        }
    }

    /// What a harvest's readback list brought back of one range.
    pub(crate) struct Back {
        /// Parts read whole: (title address, the mirror's bytes).
        pub whole: Vec<(u64, Vec<u8>)>,
        /// The compare's set and its out buffer.
        pub set: Option<(compare::Set, Vec<u8>)>,
    }

    impl FakeCard {
        pub fn new() -> FakeCard {
            FakeCard { mirror: vec![0u8; 64 * TILE as usize], twin: vec![0u8; 64 * TILE as usize], tables: HashMap::new(), marks: HashMap::new() }
        }

        /// The sync list of `plan`: the copies (mirror, `R`, tables), then
        /// the records.
        pub fn apply(&mut self, ring: &[u8], plan: &Plan) {
            apply(&mut self.mirror, ring, plan);
            for c in &plan.refs {
                let from = &ring[c.ring as usize..(c.ring + c.len) as usize];
                if c.table {
                    assert_eq!((c.len, c.at % 4), (4, 0));
                    self.tables.insert(c.at / 4, u32::from_le_bytes(from.try_into().unwrap()));
                } else {
                    self.twin[c.at as usize..(c.at + c.len) as usize].copy_from_slice(from);
                    // (Merge mode: a whole fill of a slot clears its marks.)
                    if c.len == TILE {
                        self.clear_marks((c.at / TILE) as u32);
                    }
                }
            }
            // Merge mode: the acks (the base where it still holds what the landing knew), then the
            // merges (per byte, where the ring differs from the base: mirror and base take it).
            if let Some(p) = plan.acks {
                let mut seen = HashSet::new();
                for k in 0..u64::from(p.count) {
                    let r = &ring[(p.ring + ACK_BYTES * k) as usize..][..ACK_BYTES as usize];
                    let d = |i: usize| u32::from_le_bytes(r[i..i + 4].try_into().unwrap());
                    let (key, new, old) = (d(0), d(4), d(8));
                    let at = u64::from(key & 0x0FFF_FFFF) as usize * 4;
                    assert!(key >> 28 != 0 && seen.insert(at), "an ack with no byte, or two for the dword at {at:#x} of the base");
                    let base = u32::from_le_bytes(self.twin[at..at + 4].try_into().unwrap());
                    self.twin[at..at + 4].copy_from_slice(&ack_apply(base, (key >> 28) as u8, new, old).to_le_bytes());
                    // (The ack takes its block's mark back, applied or not.)
                    self.marks.remove(&((at as u64 / TILE) as u32, (at as u64 % TILE / compare::BLOCK) as u32));
                }
            }
            // (As the card reads them: one entry a 4 KiB part, a piece of the ring a window.)
            let mut parts = 0;
            for p in &plan.merge_lists {
                assert!(p.window.is_multiple_of(super::super::scatter::WINDOW) && p.ring.is_multiple_of(16) && p.count != 0);
                for k in 0..u64::from(p.count) {
                    let e = &ring[(p.ring + merge::ENTRY_BYTES * k) as usize..][..merge::ENTRY_BYTES as usize];
                    let d = |i: usize| u64::from(u32::from_le_bytes(e[i..i + 4].try_into().unwrap()));
                    let (from, mirror, base) = (d(0), p.window + d(4), d(8));
                    assert!(from.is_multiple_of(16) && mirror.is_multiple_of(PAGE) && base.is_multiple_of(PAGE));
                    parts += 1;
                    for i in (0..PAGE as usize).step_by(4) {
                        let d = |b: &[u8], at: u64| u32::from_le_bytes(b[at as usize + i..at as usize + i + 4].try_into().unwrap());
                        let (m, b) = merge_apply(d(ring, from), d(&self.mirror, mirror), d(&self.twin, base));
                        self.mirror[mirror as usize + i..mirror as usize + i + 4].copy_from_slice(&m.to_le_bytes());
                        self.twin[base as usize + i..base as usize + i + 4].copy_from_slice(&b.to_le_bytes());
                    }
                }
            }
            assert_eq!(parts, plan.merges.iter().map(|c| c.len / PAGE).sum::<u64>(), "an entry for every part of the plan's merges");
            for (at, mask, data) in records_of(ring, plan) {
                let Some(&slot) = self.tables.get(&(at / TILE)) else { continue };
                if slot == compare::NO_SLOT {
                    continue;
                }
                let r = (u64::from(slot) * TILE + at % TILE) as usize;
                let old = u32::from_le_bytes(self.twin[r..r + 4].try_into().unwrap());
                self.twin[r..r + 4].copy_from_slice(&super::super::scatter::merge(old, mask, data).to_le_bytes());
            }
        }

        /// The readback list of harvest `epoch` (its first card work: run
        /// before its own sync list is applied) for `[at, at + len)`: whole
        /// copies, and a compare where tiles have a ready slot.
        pub fn read_back(&mut self, s: &Spine, epoch: u64, at: u64, len: u64) -> Back {
            let (mut whole, mut pieces, mut compared) = (Vec::new(), Vec::new(), Vec::new());
            s.compare_split(epoch, at, len, &mut whole, &mut pieces, &mut compared);
            let whole = whole
                .into_iter()
                .map(|(a, n)| {
                    let m = s.dir.mirror_of(a).expect("mirrored") as usize;
                    (a, self.mirror[m..m + n as usize].to_vec())
                })
                .collect();
            let set = (!pieces.is_empty()).then(|| {
                let set = s.compare_set(&pieces, compared);
                let out = if set.pairs { compare::model_find(&set, &self.mirror, &self.twin, &mut self.marks) } else { compare::model(&set, &self.mirror, &mut self.twin) };
                (set, out)
            });
            Back { whole, set }
        }

        /// Merge mode: the marks of slot `slot` go (a whole fill of the slot, a fetch).
        pub fn clear_marks(&mut self, slot: u32) {
            self.marks.retain(|k, _| k.0 != slot);
        }

        /// Whether `R` holds the mirror's bytes of title tile `tile` (which
        /// must have a slot): true whenever no card write waits there.
        pub fn settled(&self, s: &Spine, tile: u64) -> bool {
            let m = s.dir.mirror_of(tile).expect("mirrored");
            let slot = u64::from(self.tables[&(m / TILE)]);
            let (m, r, t) = (m as usize, (slot * TILE) as usize, TILE as usize);
            self.mirror[m..m + t] == self.twin[r..r + t]
        }
    }

    impl Back {
        /// The landing, with `through`: the bytes stored into title memory.
        pub fn land(&self, s: &Spine, through: u64, os: &mut FakeOs) -> u64 {
            let mut stored = 0;
            for (a, bytes) in &self.whole {
                stored += s.land(*a, bytes, through, |a, b| os.write(a, b));
            }
            if let Some((set, out)) = &self.set {
                stored += s.land_compared_with(set, out, through, OsStore(os)).expect("a sound out buffer").landing.stored;
            }
            stored
        }

        /// Whether the card-side compare found these results.
        pub fn compared(&self) -> bool {
            self.set.is_some()
        }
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

    /// 2.8b review: a card tile taken whole because write watching fails
    /// for its range comes to every harvest, written or not. It is not
    /// "dirtied by the title"; a byte that did change still counts as changed.
    #[test]
    fn the_both_set_does_not_take_failed_write_watching_for_title_writes() {
        let (s, mut os, ring, mut mem) = setup();
        let at = 0x100_0000u64;
        s.dir.add(at, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(at, TILE);
        os.unwatchable.push((at, at + TILE));
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!((p.whole_unwatched, p.diffed), (1, 1), "whole, for want of write watching");
        assert_eq!(s.both().sets, [0; 4], "nothing says the title wrote it");
        os.write(at + 5000, &[1]);
        s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(s.both().sets, [0, PAGE, 0, PAGE], "changed, still not known dirty");
        // Forced as well: the same.
        s.force(at, 1, Src::Other);
        s.harvest(4, &mut os, &ring, &mut mem, || false);
        assert_eq!(s.both().sets[0], 0);
    }

    /// 2.8b review: `page_copy_mb` (the plan's bytes) is the title bytes
    /// sent, in both modes: a record's 8 ring bytes a dword are not counted.
    #[test]
    fn a_plan_counts_the_bytes_it_sends_in_both_modes() {
        for scatter in [false, true] {
            let (s, mut os, ring, mut mem) = setup_in(scatter);
            let at = 0x100_0000u64;
            s.dir.add(at, TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, 1);
            s.card_writes(at, TILE);
            s.harvest(1, &mut os, &ring, &mut mem, || false);
            // A 1-byte run, a 9-byte run over three dwords, a 300-byte run.
            os.write(at + 3, &[1]);
            os.write(at + 4096 + 2, &[2; 9]);
            os.write(at + 8192, &[3; 300]);
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            assert_eq!(p.bytes, 1 + 9 + 300, "scatter {scatter}");
            assert_eq!((p.copies.len(), p.records()), if scatter { (1, 4) } else { (3, 0) });
            assert_eq!(p.counts.card_copy_bytes, p.bytes);
        }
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

    /// The read scope (`super::scope`): a scoped harvest takes only what it
    /// wants; private pages keep their write-watch bit and view pages their
    /// mark until a harvest wants them, and a view page taken for one address
    /// goes up at every bound address that shows it.
    #[test]
    fn a_scoped_harvest_leaves_the_rest_dirty_for_a_later_one() {
        use super::super::scope::{Tiles, Want};
        let (s, mut os, ring, mut mem) = setup();
        let private = 0x100_0000u64;
        let pool = 0x200_0000u64;
        s.dir.add(private, 4 * TILE, RegionKind::Watched).unwrap();
        s.dir.add(pool, 2 * TILE, RegionKind::Pool).unwrap();
        s.dir.bind_mark(0, 6);
        {
            // One page shown at both pool tiles.
            let mut p = s.physical();
            p.view(pool as usize, TILE as usize, 7, 0);
            p.view((pool + TILE) as usize, TILE as usize, 7, 0);
        }
        // The first harvest takes the binds (everything forced and dirty).
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        let mirror = |t: u64| s.dir.mirror_of(t).unwrap();
        let want = |ranges: &[(u64, u64)]| Want::Tiles(Tiles::of(&s.dir, ranges.to_vec()));
        os.write(private + 100, &[1]);
        os.write(private + 2 * TILE + 100, &[2]);
        os.write(pool + 5, &[3]);
        assert!(s.physical().write_fault(pool as usize, &mut os));
        // Wants private tile 0 only.
        s.set_want(want(&[(private + 8, 4)]));
        let plan = s.harvest(2, &mut os, &ring, &mut mem, || false);
        let got: Vec<u64> = plan.copies.iter().map(|c| c.mirror / TILE * TILE).collect();
        assert_eq!(got, vec![mirror(private)]);
        assert!(!os.readonly.contains(&(pool as usize)), "the view page stays open");
        // Everything again: what the scoped one left goes now, the view page at both addresses.
        let plan = s.harvest(3, &mut os, &ring, &mut mem, || false);
        let mut got: Vec<u64> = plan.copies.iter().map(|c| c.mirror / TILE * TILE).collect();
        got.dedup();
        assert_eq!(got, vec![mirror(private + 2 * TILE), mirror(pool), mirror(pool + TILE)]);
        // A view page wanted through one address goes up at both.
        os.write(pool + TILE + 9, &[4]);
        assert!(s.physical().write_fault((pool + TILE) as usize, &mut os));
        s.set_want(want(&[(pool + TILE, 1)]));
        let plan = s.harvest(4, &mut os, &ring, &mut mem, || false);
        let mut got: Vec<u64> = plan.copies.iter().map(|c| c.mirror / TILE * TILE).collect();
        got.dedup();
        assert_eq!(got, vec![mirror(pool), mirror(pool + TILE)]);
        // A want is one harvest's: the next looks at everything.
        os.write(private + 3 * TILE, &[5]);
        let plan = s.harvest(5, &mut os, &ring, &mut mem, || false);
        assert_eq!(plan.copies.len(), 1);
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
        // The subscribers' parts: the one page written, of the one bound tile.
        assert_eq!(plan.parts, vec![TileParts { address: 0x100_0000, mask: 1 << 1 }]);
        let again = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(again.copies.is_empty(), "reset by the first");
        assert!(again.parts.is_empty() && again.runs.is_empty());
        // Pages of two tiles, two parts apart in one; a write across a page boundary: both pages.
        os.write(0x100_0000 + 2 * PAGE - 1, &[4, 5]);
        os.write(0x100_0000 + 9 * PAGE + 7, &[6]);
        os.write(0x100_0000 + TILE + 15 * PAGE, &[7]);
        let plan = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(
            plan.parts,
            vec![TileParts { address: 0x100_0000, mask: 1 << 1 | 1 << 2 | 1 << 9 }, TileParts { address: 0x100_0000 + TILE, mask: 1 << 15 }]
        );
        assert_eq!(plan.runs, vec![PageRun { address: 0x100_0000, tiles: 2 }], "one entry of the parts a tile of the runs");
        // A forced tile is whole, whatever was written of it.
        s.force(0x100_0000, 1, Src::Other);
        os.write(0x100_0000 + 100, &[8]);
        let plan = s.harvest(4, &mut os, &ring, &mut mem, || false);
        assert_eq!(plan.parts, vec![TileParts { address: 0x100_0000, mask: u16::MAX }]);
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
        // A tracked tile's written pages, as a bound tile's.
        assert_eq!(p.parts, vec![TileParts { address: 0x100_0000, mask: 1 }, TileParts { address: 0x100_0000 + 2 * TILE, mask: 1 }]);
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

    /// A pre-round's dirty parts are the next harvest's too: their bytes go
    /// up and every subscriber gets them, exactly as if no pre-round had
    /// run; those nothing wrote again are named in `seen`.
    /// The read scope (`super::scope`): parts a pre-round found (their write watch already reset) that a
    /// scoped harvest does not want stay remembered and go with a later harvest that wants them.
    #[test]
    fn a_pre_rounds_parts_outside_a_scoped_harvest_wait_for_one_that_wants_them() {
        use super::super::scope::{Tiles, Want};
        let (s, mut os, ring, mut mem) = setup();
        let base = 0x100_0000u64;
        s.dir.add(base, 2 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 2);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        os.write(base + 5000, &[1]);
        os.write(base + TILE + 5000, &[2]);
        let found = s.pre_watch(&mut os, &[(base, base + 2 * TILE)]);
        assert_eq!(found.len(), 2);
        assert!(os.watched.is_empty(), "the pre-round reset both");
        s.set_want(Want::Tiles(Tiles::of(&s.dir, vec![(base, 1)])));
        let plan = s.harvest(2, &mut os, &ring, &mut mem, || false);
        let got: Vec<u64> = plan.copies.iter().map(|c| c.mirror / TILE * TILE).collect();
        assert_eq!(got, vec![s.dir.mirror_of(base).unwrap()]);
        let plan = s.harvest(3, &mut os, &ring, &mut mem, || false);
        let got: Vec<u64> = plan.copies.iter().map(|c| c.mirror / TILE * TILE).collect();
        assert_eq!(got, vec![s.dir.mirror_of(base + TILE).unwrap()], "remembered for the next harvest");
    }

    #[test]
    fn a_pre_rounds_parts_are_the_next_harvests_too() {
        let (s, mut os, ring, mut mem) = setup();
        let base = 0x100_0000u64;
        s.dir.add(base, 4 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 3);
        let heap = [(base + 8, base + 2 * TILE)];
        os.write(base + 5000, &[1, 2, 3]);
        os.write(base + TILE + 9 * PAGE, &[4]);
        // Outside the pre-round's range (tile 2), and in an unbound tile (3).
        os.write(base + 2 * TILE + 7, &[5]);
        os.write(base + 3 * TILE, &[6]);
        let found = s.pre_watch(&mut os, &heap);
        assert_eq!(found, vec![TileParts { address: base, mask: 1 << 1 }, TileParts { address: base + TILE, mask: 1 << 9 }]);
        assert!(os.watched.contains(&(base + 2 * TILE)), "the pre-round asks only for its ranges: tile 2 is not reset");
        assert!(s.pre_watch(&mut os, &heap).is_empty(), "reset: a second pre-round finds nothing new");
        s.early_seen(&found);
        let plan = s.harvest(1, &mut os, &ring, &mut mem, || false);
        // The mirror gets the pre-round's pages and the harvest's own.
        let mut sent: Vec<(u64, u64)> = plan.copies.iter().map(|c| (c.mirror, c.len)).collect();
        sent.sort_unstable();
        assert_eq!(sent, vec![(PAGE, PAGE), (TILE + 9 * PAGE, PAGE), (2 * TILE, PAGE)]);
        let mut mirror = vec![0u8; 4 * TILE as usize];
        apply(&mut mirror, &mem, &plan);
        assert_eq!((&mirror[5000..5003], mirror[(TILE + 9 * PAGE) as usize], mirror[2 * TILE as usize + 7]), (&[1u8, 2, 3][..], 4, 5));
        // Every subscriber gets them in the runs and the parts.
        assert_eq!(plan.runs, vec![PageRun { address: base, tiles: 3 }]);
        assert_eq!(
            plan.parts,
            vec![TileParts { address: base, mask: 1 << 1 }, TileParts { address: base + TILE, mask: 1 << 9 }, TileParts { address: base + 2 * TILE, mask: 1 }]
        );
        assert_eq!(plan.seen, found, "nothing wrote them after the pre-round's reset");
        // Once: the next harvest has nothing.
        let again = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(nothing(&again) && again.parts.is_empty() && again.seen.is_empty());
    }

    /// A page written again after a pre-round took it is the harvest's own
    /// find (not `seen`); so is a part no subscriber took, a part of a tile
    /// that is forced, and nothing of a pre-round is lost over two of them.
    #[test]
    fn a_part_written_again_after_a_pre_round_is_not_seen() {
        let (s, mut os, ring, mut mem) = setup();
        let base = 0x100_0000u64;
        s.dir.add(base, 4 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 4);
        let heap = [(base, base + 4 * TILE)];
        os.write(base, &[1]);
        os.write(base + 3 * PAGE, &[1]);
        os.write(base + TILE, &[1]);
        os.write(base + 2 * TILE, &[1]);
        let first = s.pre_watch(&mut os, &heap);
        assert_eq!(first.len(), 3);
        s.early_seen(&first);
        // Part 0 of tile 0 again, and a new part of it; tile 3 for the first time.
        os.write(base + 1, &[2]);
        os.write(base + 5 * PAGE, &[2]);
        os.write(base + 3 * TILE, &[2]);
        let second = s.pre_watch(&mut os, &heap);
        assert_eq!(second, vec![TileParts { address: base, mask: 1 | 1 << 5 }, TileParts { address: base + 3 * TILE, mask: 1 }]);
        // Its subscriber failed: `early_seen` is not called for the second.
        // Tile 1's part is written once more, after both; tile 2 is forced.
        os.write(base + TILE + 2, &[3]);
        s.force(base + 2 * TILE, 1, Src::Other);
        let plan = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!(
            plan.parts,
            vec![
                TileParts { address: base, mask: 1 | 1 << 3 | 1 << 5 },
                TileParts { address: base + TILE, mask: 1 },
                TileParts { address: base + 2 * TILE, mask: u16::MAX },
                TileParts { address: base + 3 * TILE, mask: 1 },
            ]
        );
        // Seen: only part 3 of tile 0 (taken by the first pre-round's
        // subscriber and not written since).
        assert_eq!(plan.seen, vec![TileParts { address: base, mask: 1 << 3 }]);
        let mut mirror = vec![0u8; 4 * TILE as usize];
        apply(&mut mirror, &mem, &plan);
        assert_eq!((mirror[0], mirror[1], mirror[3 * PAGE as usize], mirror[5 * PAGE as usize]), (1, 2, 1, 2));
        assert_eq!((mirror[TILE as usize], mirror[TILE as usize + 2], mirror[2 * TILE as usize], mirror[3 * TILE as usize]), (1, 3, 1, 2));
    }

    /// A pre-round looks only at write-watched memory the harvest watches:
    /// a range write watching cannot see is left to the harvest whole, as
    /// before; a tracked tile (not bound) is found and handed out, never
    /// copied; unwatched tiles and view memory are not asked for.
    #[test]
    fn a_pre_round_leaves_what_it_cannot_watch_to_the_harvest() {
        let (s, mut os, ring, mut mem) = setup();
        let base = 0x100_0000u64;
        s.dir.add(base, 2 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 2);
        os.unwatchable.push((base, base + 2 * TILE));
        os.write(base + 9, &[1]);
        assert!(s.pre_watch(&mut os, &[(base, base + 2 * TILE)]).is_empty());
        let plan = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!((plan.whole_unwatched, plan.seen.len()), (2, 0), "whole at the harvest, as with no pre-round");
        // A tracked tile, and one neither bound nor tracked.
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(base, 3 * TILE, RegionKind::Watched).unwrap();
        let _tracked = s.track(base + TILE, TILE).unwrap();
        let _ = s.harvest(1, &mut os, &ring, &mut mem, || false);
        os.write(base + TILE + 2 * PAGE, &[7]);
        os.write(base + 2 * TILE, &[8]);
        let found = s.pre_watch(&mut os, &[(base, base + 3 * TILE)]);
        assert_eq!(found, vec![TileParts { address: base + TILE, mask: 1 << 2 }]);
        assert!(os.watched.contains(&(base + 2 * TILE)), "a tile the harvest does not watch is not reset");
        s.early_seen(&found);
        let plan = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(nothing(&plan), "tracked, not bound: nothing is copied");
        assert_eq!((plan.parts.clone(), plan.seen), (found.clone(), found));
        // A pool region (view memory) is the guards': never asked for.
        let (s, mut os, _, _) = setup();
        s.dir.add(base, TILE, RegionKind::Pool).unwrap();
        s.dir.bind_mark(0, 1);
        os.write(base, &[1]);
        assert!(s.pre_watch(&mut os, &[(base, base + TILE)]).is_empty());
        assert!(os.watched.contains(&base));
    }

    #[test]
    fn a_mixed_page_keeps_the_cards_bytes() {
        all_modes(a_mixed_page_keeps_the_cards_bytes_in);
    }

    fn a_mixed_page_keeps_the_cards_bytes_in(mode: Mode) {
        let (s, mut os, ring, mut mem) = setup_mode(mode);
        let mut card = FakeCard::new();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        os.write(0x100_0000, &[7; 64]);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.bytes, TILE, "the tile once more, as last sent");
        card.apply(&mem, &p);
        // The card writes bytes 100..104 (in the mirror only).
        card.mirror[100..104].copy_from_slice(&[0xAA; 4]);
        // The title writes bytes 0..4 of the same page.
        os.write(0x100_0000, &[1, 1, 1, 1]);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.diffed, 1);
        card.apply(&mem, &p);
        assert_eq!(card.mirror[0..4], [1, 1, 1, 1]);
        assert_eq!(card.mirror[100..104], [0xAA; 4], "the card's bytes stay");
        assert_eq!(card.mirror[4..64], [7; 60]);
        if mode.compare {
            // The reference took the title's bytes and not the card's: the
            // next compare finds exactly the card's block, and lands it.
            assert_eq!(card.twin[0..4], [1, 1, 1, 1], "our write went into R too, {mode:?}");
            assert_ne!(card.twin[100..104], [0xAA; 4]);
            let back = card.read_back(&s, 4, 0x100_0000, TILE);
            assert!(back.compared());
            assert_eq!(back.land(&s, 3, &mut os), 4, "the card's four bytes, {mode:?}");
            assert_eq!(os.mem[&0x100_0000][100..104], [0xAA; 4]);
            assert!(card.settled(&s, 0x100_0000));
        }
    }

    #[test]
    fn a_same_value_rewrite_reaches_the_mirror() {
        all_modes(a_same_value_rewrite_reaches_the_mirror_in);
    }

    fn a_same_value_rewrite_reaches_the_mirror_in(mode: Mode) {
        let (s, mut os, ring, mut mem) = setup_mode(mode);
        let mut card = FakeCard::new();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        // The card bumps a counter at 0 (mirror only), read back and landed.
        card.mirror[0..4].copy_from_slice(&[5, 0, 0, 0]);
        let back = card.read_back(&s, 2, 0x100_0000, TILE);
        assert_eq!(back.compared(), mode.compare, "{mode:?}");
        let stored = back.land(&s, 1, &mut os);
        assert_eq!(stored, 1, "only the card's byte is stored, {mode:?}");
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(nothing(&p), "the landing's store goes nowhere");
        // The title resets it to 0.
        os.write(0x100_0000, &[0; 4]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        assert_eq!(card.mirror[0..4], [0; 4], "the title's reset is the last store, {mode:?}");
        if mode.compare {
            assert!(card.settled(&s, 0x100_0000), "R has the reset too");
            let back = card.read_back(&s, 3, 0x100_0000, TILE);
            assert_eq!(back.land(&s, 2, &mut os), 0, "nothing more to find");
        }
    }

    #[test]
    fn the_landing_keeps_title_stores_to_bytes_the_card_did_not_change() {
        all_modes(the_landing_keeps_title_stores_to_bytes_the_card_did_not_change_in);
    }

    fn the_landing_keeps_title_stores_to_bytes_the_card_did_not_change_in(mode: Mode) {
        let (s, mut os, ring, mut mem) = setup_mode(mode);
        let mut card = FakeCard::new();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        // While the batch runs the card writes bytes 8..12 and the title 100..104.
        card.mirror[8..12].copy_from_slice(&[9; 4]);
        os.write(0x100_0000 + 100, &[7; 4]);
        let back = card.read_back(&s, 2, 0x100_0000, TILE);
        back.land(&s, 1, &mut os);
        assert_eq!(os.mem[&0x100_0000][8..12], [9; 4], "the card's bytes landed, {mode:?}");
        assert_eq!(os.mem[&0x100_0000][100..104], [7; 4], "the title's store is kept");
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        assert_eq!(card.mirror[100..104], [7; 4], "and goes up");
        assert_eq!(card.mirror[8..12], [9; 4]);
        assert!(!mode.compare || card.settled(&s, 0x100_0000));
    }

    #[test]
    fn a_landing_leaves_what_a_later_harvest_sent() {
        all_modes(a_landing_leaves_what_a_later_harvest_sent_in);
    }

    fn a_landing_leaves_what_a_later_harvest_sent_in(mode: Mode) {
        let (s, mut os, ring, mut mem) = setup_mode(mode);
        let mut card = FakeCard::new();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        // Batch A (sent after harvest 1) writes 8..12 on the card; meanwhile the
        // title stores 100..104, and harvest 2 (for batch B) sends it.
        card.mirror[8..12].copy_from_slice(&[9; 4]);
        let back = card.read_back(&s, 2, 0x100_0000, TILE); // A's read-back, before B's sync
        os.write(0x100_0000 + 100, &[7; 4]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        // A lands now, after harvest 2 went out: its stale 100..104 must not land.
        let stored = back.land(&s, 1, &mut os);
        assert_eq!(stored, 4, "only the card's bytes, {mode:?}");
        assert_eq!(os.mem[&0x100_0000][100..104], [7; 4], "the title's store is kept");
        assert_eq!(os.mem[&0x100_0000][8..12], [9; 4]);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert!(nothing(&p), "last sent agrees with the mirror");
        assert_eq!(card.mirror[100..104], [7; 4]);
        // And a later same-value store still goes up.
        os.write(0x100_0000 + 8, &[0; 4]);
        let p = s.harvest(4, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        assert_eq!(card.mirror[8..12], [0; 4]);
        assert!(!mode.compare || card.settled(&s, 0x100_0000));
    }

    #[test]
    fn a_byte_both_wrote_in_one_batch_ends_as_the_titles_everywhere() {
        all_modes(a_byte_both_wrote_in_one_batch_ends_as_the_titles_everywhere_in);
    }

    fn a_byte_both_wrote_in_one_batch_ends_as_the_titles_everywhere_in(mode: Mode) {
        let (s, mut os, ring, mut mem) = setup_mode(mode);
        let mut card = FakeCard::new();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        // The card writes byte 20 = 9 while the title stores byte 20 = 7, sent by harvest 2.
        card.mirror[20] = 9;
        let back = card.read_back(&s, 2, 0x100_0000, TILE);
        os.write(0x100_0000 + 20, &[7]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        assert_eq!(back.land(&s, 1, &mut os), 0, "{mode:?}");
        assert_eq!((os.mem[&0x100_0000][20], card.mirror[20]), (7, 7), "title and mirror agree");
        assert!(nothing(&s.harvest(3, &mut os, &ring, &mut mem, || false)));
        assert!(!mode.compare || card.settled(&s, 0x100_0000), "and R agrees");
    }

    /// C10, results before signals. Batch B writes a counter on the card (5
    /// over 0) and is followed by a value the title waits on (its "done").
    /// B's result reaches title memory with the readback of the next harvest
    /// (`narrow`). The title, once told "done", (a) stores the old value 0
    /// before that harvest's scan, or (b) stores 7 after the scan and before
    /// the readback lands; told later, it stores when told. On the console
    /// the title's store is the last one in both cases. The order is the
    /// landing's own (`line::landing::Hold`, `narrow::Results`): with results
    /// first off (the old path) "done" lands with B, and the title's store is
    /// lost in every mode; with it on, "done" waits for the readback.
    #[test]
    fn c10_a_title_store_after_its_batch_is_told_done_ends_as_the_titles() {
        let mut lost = Vec::new();
        for on in [false, true] {
            for after_scan in [false, true] {
                for compare in [false, true] {
                    for scatter in [false, true] {
                        let mode = Mode { scatter, compare };
                        let title = if after_scan { 7 } else { 0 };
                        let got = c10_run(mode, after_scan, on);
                        if got != (title, title) {
                            lost.push((on, format!("{mode:?} after the scan {after_scan}: (title, mirror) = {got:?}, the title stored {title}")));
                        }
                    }
                }
            }
        }
        let (old, new): (Vec<_>, Vec<_>) = lost.into_iter().partition(|x| !x.0);
        assert!(new.is_empty(), "results first: the title's store is lost:\n{}", new.into_iter().map(|x| x.1).collect::<Vec<_>>().join("\n"));
        assert_eq!(old.len(), 8, "the old path loses the title's store in every case (the defect this test is for): {old:?}");
    }

    /// One case of the test above: (title memory, mirror) at the counter in the end.
    fn c10_run(mode: Mode, after_scan: bool, on: bool) -> (u8, u8) {
        use crate::line::Landing;
        use crate::line::landing::Hold;
        let (s, mut os, ring, mut mem) = setup_mode(mode);
        let mut card = FakeCard::new();
        let (mut results, mut hold) = (super::super::narrow::Results::new(), Hold::default());
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        results.taken(1, []);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        // Batch B is sent (the line hands its range over), its "done" put
        // behind it (what it waits for: the tickets handed over so far).
        results.handed(1);
        let done = Landing::Value { address: 0x200_0000, value: 1, wide: false };
        let needs = if on { results.issued() } else { 0 };
        // B runs: the card bumps the counter. B lands.
        card.mirror[0..4].copy_from_slice(&[5, 0, 0, 0]);
        let mut told = hold.offer(2, needs, done, 0, results.upto()).is_some();
        let title = if after_scan { 7u8 } else { 0 };
        let mut stored = false;
        let mut act = |told: bool, now: bool, os: &mut FakeOs| {
            if told && now && !stored {
                os.write(0x100_0000, &[title, 0, 0, 0]);
                stored = true;
            }
        };
        act(told, !after_scan, &mut os);
        // Harvest 2 takes B's range: its readback list (first card work), its
        // scan, its sync.
        results.taken(2, [1]);
        let back = card.read_back(&s, 2, 0x100_0000, TILE);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        act(told, after_scan, &mut os);
        // The batch that took harvest 2 lands: the readback, then `Harvested`.
        back.land(&s, 1, &mut os);
        results.landed(2);
        let let_go = hold.take(results.upto());
        assert!(on || let_go.is_empty(), "nothing is held on the old path");
        told |= let_go.iter().any(|h| h.landing == done);
        assert!(told, "the title is told by now");
        act(told, true, &mut os);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        (os.mem[&0x100_0000][0], card.mirror[0])
    }

    /// C10, the counter: a landing is told "last sent" (as of its `through`)
    /// right before each run it stores; title memory that differs from it
    /// there is a title store no harvest read, about to be overwritten.
    #[test]
    fn a_landing_says_what_it_stores_over() {
        use std::cell::Cell;
        struct Over<'a> {
            os: &'a mut FakeOs,
            over: &'a Cell<u64>,
            told: &'a Cell<u64>,
        }
        impl Store for Over<'_> {
            fn run(&mut self, at: u64, bytes: &[u8], _whole: bool) {
                self.os.write(at, bytes);
            }
            fn over(&mut self, at: u64, then: &[u8]) {
                self.told.set(self.told.get() + then.len() as u64);
                for (i, b) in then.iter().enumerate() {
                    let a = at + i as u64;
                    let now = self.os.mem.get(&(a / TILE * TILE)).map_or(0, |t| t[(a % TILE) as usize]);
                    self.over.set(self.over.get() + u64::from(now != *b));
                }
            }
        }
        for mode in [Mode { scatter: false, compare: false }, Mode { scatter: true, compare: true }] {
            for title_stores in [false, true] {
                let (s, mut os, ring, mut mem) = setup_mode(mode);
                let mut card = FakeCard::new();
                s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
                s.dir.bind_mark(0, 1);
                s.card_writes(0x100_0000, TILE);
                let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
                card.apply(&mem, &p);
                card.mirror[0..4].copy_from_slice(&[5, 6, 0, 0]);
                let back = card.read_back(&s, 2, 0x100_0000, TILE);
                let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
                card.apply(&mem, &p);
                if title_stores {
                    // After the scan, before the landing: byte 0 only.
                    os.write(0x100_0000, &[7]);
                }
                let (over, told) = (Cell::new(0), Cell::new(0));
                for (a, bytes) in &back.whole {
                    s.land_traced_with(Landed::Written, *a, bytes, 1, Over { os: &mut os, over: &over, told: &told });
                }
                if let Some((set, out)) = &back.set {
                    s.land_compared_with(set, out, 1, Over { os: &mut os, over: &over, told: &told }).unwrap();
                }
                assert_eq!(told.get(), 2, "the two bytes the card changed, {mode:?}");
                assert_eq!(over.get(), u64::from(title_stores), "{mode:?}, the title stored: {title_stores}");
            }
        }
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

    /// 2.8l: with `VICTORY_LAND_SPLIT` on, a landing's tile work is cut in
    /// prep, diff and store, with its span and undo runs; with it off, none of
    /// them moves. (Both landing paths: `land_piece` by a whole entry,
    /// `land_tile` by a compare set.) Tests that run beside this one may land
    /// too, so the on-phase only reads that each part moved.
    #[test]
    fn the_landing_split_is_there_with_the_setting_on_and_absent_off() {
        use crate::budget::{Counter as C, total};
        let parts = [C::LandPrepNs, C::LandDiffNs, C::LandStoreNs, C::LandSpanBytes, C::LandUndoRuns, C::LandDecodeNs];
        let land_both = || {
            // A whole entry (land_piece), with an undo run to replay and a byte to store.
            let (s, mut os, ring, mut mem) = setup();
            s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, 1);
            s.card_writes(0x100_0000, TILE);
            s.harvest(1, &mut os, &ring, &mut mem, || false);
            os.write(0x100_0000 + 4, &[1]);
            s.harvest(2, &mut os, &ring, &mut mem, || false);
            let mut got = Vec::new();
            s.land(0x100_0000, &[0, 0, 0, 0, 2, 0, 0, 0, 5], 1, |a, b| got.push((a, b.to_vec())));
            assert_eq!(got, vec![(0x100_0008, vec![5])], "byte 4 is the title's later one; byte 8 is the card's");
            // A compare set (land_tile), the same shape.
            let (s, mut os, ring, mut mem) = setup_mode(Mode { scatter: true, compare: true });
            let mut card = FakeCard::new();
            s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, 1);
            s.card_writes(0x100_0000, TILE);
            let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            card.mirror[20] = 9;
            card.mirror[40] = 3;
            let back = card.read_back(&s, 2, 0x100_0000, TILE);
            os.write(0x100_0000 + 20, &[7]);
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            assert_eq!(back.land(&s, 1, &mut os), 1, "byte 40 only: byte 20 was the title's later one");
        };
        landsplit::set(Some(false));
        let before = parts.map(total);
        land_both();
        assert_eq!(parts.map(total), before, "off: no part moves");
        landsplit::set(Some(true));
        let before = parts.map(total);
        land_both();
        let after = parts.map(total);
        landsplit::set(None);
        for (i, c) in parts.iter().enumerate() {
            // (With `VICTORY_LAND_SLIM` on (the default) the slim take is timed as a whole into the store part: prep, diff and
            // the undo runs stay 0 there.)
            if slim::slim() && matches!(c, C::LandPrepNs | C::LandDiffNs | C::LandUndoRuns) {
                continue;
            }
            assert!(after[i] > before[i], "on: {c:?} moved");
        }
    }

    #[test]
    fn a_put_back_undoes_its_own_last_sent_and_resends_exactly() {
        all_modes(a_put_back_undoes_its_own_last_sent_and_resends_exactly_in);
    }

    fn a_put_back_undoes_its_own_last_sent_and_resends_exactly_in(mode: Mode) {
        let scatter = mode.scatter;
        let (s, mut os, ring, mut mem) = setup_mode(mode);
        let mut card = FakeCard::new();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        // A batch writes byte 30 on the card; the title stores byte 10; harvest 2's
        // sync list is lost.
        card.mirror[30] = 9;
        let back = card.read_back(&s, 2, 0x100_0000, TILE);
        os.write(0x100_0000 + 10, &[5]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        s.put_back(&p);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.copies.len() as u64 + p.records(), 1, "exactly the title's byte again, not the tile whole");
        assert_eq!((p.copies.len(), p.records()), if scatter { (0, 1) } else { (1, 0) });
        card.apply(&mem, &p);
        back.land(&s, 1, &mut os);
        assert_eq!((card.mirror[10], card.mirror[30]), (5, 9), "the card's byte survives in the mirror");
        assert_eq!((os.mem[&0x100_0000][10], os.mem[&0x100_0000][30]), (5, 9));
        assert!(nothing(&s.harvest(4, &mut os, &ring, &mut mem, || false)));
        assert!(!mode.compare || card.settled(&s, 0x100_0000), "a put-back plan's writes reached neither the mirror nor R");
    }

    /// Step 7: a whole send whose sync list is put back fills no slot: the
    /// tile's part of a range is read back whole until a whole send has run,
    /// and is compared from the harvest after that one.
    #[test]
    fn a_put_back_whole_send_leaves_the_slot_not_ready() {
        both_modes(|scatter| {
            let (s, mut os, ring, mut mem) = setup_mode(Mode { scatter, compare: true });
            let mut card = FakeCard::new();
            s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, 1);
            s.card_writes(0x100_0000, TILE);
            os.write(0x100_0000 + 40, &[3; 4]);
            // Harvest 1 carries the whole send; its list is not recorded.
            let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
            assert_eq!((p.counts.card_first, p.refs.len()), (1, 2), "the table entry and the slot's copy");
            s.put_back(&p);
            assert!(!card.read_back(&s, 2, 0x100_0000, TILE).compared(), "no slot is ready: whole");
            // Harvest 2 sends it whole again; this one runs.
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            assert_eq!(p.counts.card_first, 1);
            card.apply(&mem, &p);
            assert!(card.settled(&s, 0x100_0000));
            assert!(!card.read_back(&s, 2, 0x100_0000, TILE).compared(), "harvest 2's compare runs before its own sync list");
            // From harvest 3 on the tile is compared.
            card.mirror[50] = 8;
            let back = card.read_back(&s, 3, 0x100_0000, TILE);
            assert!(back.compared());
            assert_eq!(back.land(&s, 2, &mut os), 1);
            assert_eq!(os.mem[&0x100_0000][50], 8);
            // A harvest whose lists are never sent (it panicked, or nobody
            // took it) is the same for a slot its whole send would fill.
            s.forget_sent(0x100_0000, TILE, Src::Other);
            let p = s.harvest(4, &mut os, &ring, &mut mem, || false);
            assert_eq!(p.counts.card_first, 1);
            s.sync_unsent(4);
            assert!(!card.read_back(&s, 5, 0x100_0000, TILE).compared(), "filled by a list never sent: not ready");
        });
    }

    /// Review of step 2: a harvest whose lists are never sent (it panicked,
    /// or nobody took it) is undone like a plan put back. A card tile it
    /// sent whole has no "last sent" again, so the next harvest sends it
    /// whole by the normal path (before: "last sent" stayed, the missed send
    /// was never repeated, and with the compare on the tile's slot was never
    /// ready again); a card tile it sent runs of gets exactly those bytes
    /// sent again.
    #[test]
    fn a_harvest_never_sent_is_undone_and_its_whole_send_repeated() {
        all_modes(|mode| {
            let (s, mut os, ring, mut mem) = setup_mode(mode);
            let mut card = FakeCard::new();
            let (a, b) = (0x100_0000u64, 0x100_0000 + TILE);
            s.dir.add(a, 2 * TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, 2);
            // Tile b is a card tile with "last sent" (harvest 1 ran).
            os.write(b + 40, &[1; 4]);
            s.card_writes(b, TILE);
            let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            let b_sent = s.last_sent(b).expect("a card tile with last sent");
            // The title stores into both; tile a becomes a card tile. Harvest
            // 2 sends a whole and a run of b, and its lists are never sent.
            os.write(a + 8, &[7; 4]);
            os.write(b + 40, &[9; 4]);
            s.card_writes(a, TILE);
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            assert_eq!(p.counts.card_first, 1, "{mode:?}");
            assert!(s.last_sent(a).is_some() && s.last_sent(b).unwrap()[40..44] == [9; 4]);
            s.sync_unsent(2);
            assert!(s.last_sent(a).is_none(), "{mode:?}: the whole send never ran: no last sent");
            assert_eq!(s.last_sent(b).unwrap(), b_sent, "{mode:?}: the run is put back");
            assert!(s.is_forced(b), "{mode:?}: and the tile comes again");
            assert!(!card.read_back(&s, 3, a, TILE).compared(), "{mode:?}: no slot is ready");
            // Harvest 3 repeats both; this one runs.
            let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
            assert_eq!(p.counts.card_first, 1, "{mode:?}: the missed whole send is repeated");
            card.apply(&mem, &p);
            for (k, t) in [a, b].into_iter().enumerate() {
                assert_eq!(card.mirror[k * TILE as usize..(k + 1) * TILE as usize], os.mem[&t][..], "{mode:?}: the mirror holds title memory, tile {k}");
            }
            assert!(nothing(&s.harvest(4, &mut os, &ring, &mut mem, || false)), "{mode:?}");
            // With the compare on, the tile is compared again from the
            // harvest after its whole send.
            card.mirror[50] = 8;
            let back = card.read_back(&s, 5, a, TILE);
            assert_eq!(back.compared(), mode.compare, "{mode:?}");
            assert_eq!(back.land(&s, 4, &mut os), 1, "{mode:?}");
            assert_eq!(os.mem[&a][50], 8);
            assert!(!mode.compare || (card.settled(&s, a) && card.settled(&s, b)));
        });
    }

    /// A harvest nobody took, found stale when later harvests have visited
    /// its tiles on top of it: the undo log cannot be unwound in order, so
    /// "last sent" goes and the tile is sent whole.
    #[test]
    fn an_unsent_harvest_under_later_ones_drops_last_sent() {
        both_modes(|scatter| {
            let (s, mut os, ring, mut mem) = setup_mode(Mode { scatter, compare: true });
            let mut card = FakeCard::new();
            let a = 0x100_0000u64;
            s.dir.add(a, TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, 1);
            os.write(a + 40, &[1; 4]);
            s.card_writes(a, TILE);
            let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            // Harvests 2 and 3 each send a run; neither list is ever sent.
            os.write(a + 40, &[2; 4]);
            assert!(!nothing(&s.harvest(2, &mut os, &ring, &mut mem, || false)));
            os.write(a + 900, &[3; 4]);
            assert!(!nothing(&s.harvest(3, &mut os, &ring, &mut mem, || false)));
            s.sync_unsent(2);
            assert!(s.last_sent(a).is_none(), "harvest 3's visit lies on top: last sent is dropped");
            assert!(!card.read_back(&s, 4, a, TILE).compared(), "and the slot is not ready");
            s.sync_unsent(3);
            let p = s.harvest(4, &mut os, &ring, &mut mem, || false);
            assert_eq!(p.counts.card_first, 1, "whole, from title memory");
            card.apply(&mem, &p);
            assert_eq!(card.mirror[..TILE as usize], os.mem[&a][..]);
            assert!(card.settled(&s, a));
        });
    }

    /// Step 7: a tile with no ready slot falls back to the whole copy: its
    /// whole send is in this harvest's own sync list (the compare runs
    /// before it), or the reference is full. A range over a ready tile and
    /// one that is not is split between the two.
    #[test]
    fn a_tile_with_no_ready_slot_is_read_back_whole() {
        let (s, mut os, ring, mut mem) = setup_in(true);
        // A reference of one slot.
        s.set_compare(TILE, compare::CAP_MAX);
        let mut card = FakeCard::new();
        s.dir.add(0x100_0000, 3 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 3);
        s.card_writes(0x100_0000, 2 * TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        assert_eq!(s.compare_slots(), Some((1, 1)));
        assert_eq!(card.tables[&1], compare::NO_SLOT, "the tile that found no room says so in its table");
        assert_eq!(s.compare_no_room(), 1, "and the full reference is counted (and said, once)");
        // The same harvest: nothing is ready yet.
        let (mut whole, mut pieces, mut compared) = (Vec::new(), Vec::new(), Vec::new());
        s.compare_split(1, 0x100_0000 + 100, 2 * TILE, &mut whole, &mut pieces, &mut compared);
        assert_eq!((whole, pieces.len(), compared.len()), (vec![(0x100_0000 + 100, 2 * TILE)], 0, 0));
        // The next: tile 0 is compared, tile 1 (no slot) and tile 2 (not a
        // card tile) are read whole, as one range.
        let (mut whole, mut pieces, mut compared) = (Vec::new(), Vec::new(), Vec::new());
        s.compare_split(2, 0x100_0000 + 100, 3 * TILE - 200, &mut whole, &mut pieces, &mut compared);
        assert_eq!(whole, vec![(0x100_0000 + TILE, 2 * TILE - 100)]);
        assert_eq!(compared, vec![(0x100_0000 + 100, TILE - 100)]);
        assert_eq!(pieces, vec![compare::Piece { tile: 0x100_0000, mirror: 0, slot: 0, from: 100, to: TILE as u32 }]);
        // Both halves land: the card wrote both tiles.
        card.mirror[200] = 1;
        card.mirror[TILE as usize + 200] = 2;
        // A scatter record on the tile with no slot stores the mirror only.
        os.write(0x100_0000 + TILE + 8, &[6]);
        let back = card.read_back(&s, 2, 0x100_0000, 2 * TILE);
        assert!(back.compared() && back.whole.len() == 1);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        let twin = card.twin.clone();
        card.apply(&mem, &p);
        assert_eq!((card.mirror[TILE as usize + 8], card.twin == twin), (6, true), "R is not touched for a tile with no slot");
        assert_eq!(back.land(&s, 1, &mut os), 2);
        assert_eq!((os.mem[&0x100_0000][200], os.mem[&(0x100_0000 + TILE)][200]), (1, 2));
    }

    /// Step 7: "last sent" dropped between a compare and its landing (a
    /// remap, a resend): the landing stores nothing there, the tile goes up
    /// whole from title memory, its slot is filled again by that send and
    /// later card writes are found again.
    #[test]
    fn a_forget_between_a_compare_and_its_landing_stores_nothing_and_fills_the_slot_again() {
        both_modes(|scatter| {
            let (s, mut os, ring, mut mem) = setup_mode(Mode { scatter, compare: true });
            let mut card = FakeCard::new();
            s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, 1);
            s.card_writes(0x100_0000, TILE);
            let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            card.mirror[300] = 9;
            let back = card.read_back(&s, 2, 0x100_0000, TILE);
            assert!(back.compared());
            s.forget_sent(0x100_0000, TILE, Src::Other);
            os.write(0x100_0000 + 8, &[7; 4]);
            assert_eq!(back.land(&s, 1, &mut os), 0, "nothing tells the card's bytes from stale ones");
            assert_eq!(os.mem[&0x100_0000][300], 0);
            assert!(!card.read_back(&s, 2, 0x100_0000, TILE).compared(), "not ready while last sent is gone");
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            assert_eq!(p.counts.card_first, 1, "whole, from title memory");
            card.apply(&mem, &p);
            assert_eq!(card.mirror[..TILE as usize], os.mem[&0x100_0000][..]);
            assert!(card.settled(&s, 0x100_0000), "the slot is filled again");
            // A later card write is found and lands.
            card.mirror[301] = 4;
            let back = card.read_back(&s, 3, 0x100_0000, TILE);
            assert!(back.compared());
            assert_eq!(back.land(&s, 2, &mut os), 1);
            assert_eq!(os.mem[&0x100_0000][301], 4);
            assert!(nothing(&s.harvest(3, &mut os, &ring, &mut mem, || false)));
        });
    }

    /// Step 7, the first departure from the spec: a found block lands
    /// whole. A card result in the block that lies outside the range this
    /// harvest took (another batch's write, its range handed to the next
    /// harvest) is taken into `R` by the compare, so it must land now: the
    /// next compare no longer sees it.
    #[test]
    fn a_found_block_lands_whole_so_nothing_the_reference_took_is_lost() {
        let (s, mut os, ring, mut mem) = setup_mode(Mode { scatter: true, compare: true });
        let mut card = FakeCard::new();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        // Batch A wrote bytes 0..4, batch B bytes 100..104 of the same block;
        // only A's range (0..50) is in harvest 2's hand-over.
        card.mirror[0..4].copy_from_slice(&[1; 4]);
        card.mirror[100..104].copy_from_slice(&[2; 4]);
        let back = card.read_back(&s, 2, 0x100_0000, 50);
        assert_eq!(back.land(&s, 1, &mut os), 8, "both batches' bytes land with the block");
        assert_eq!((&os.mem[&0x100_0000][0..4], &os.mem[&0x100_0000][100..104]), (&[1u8; 4][..], &[2u8; 4][..]));
        // B's range comes with harvest 3: nothing is left to find, and nothing is lost.
        let back = card.read_back(&s, 3, 0x100_0000 + 100, 4);
        assert_eq!(back.land(&s, 2, &mut os), 0);
        assert!(nothing(&s.harvest(3, &mut os, &ring, &mut mem, || false)), "last sent has the card's bytes");
        assert_eq!(card.mirror[..TILE as usize], os.mem[&0x100_0000][..], "mirror and title memory agree, every byte");
    }

    /// Step 7: random rounds of title stores (short and long runs), card
    /// writes, compares landed at once or one harvest late, in both send
    /// modes: at the end title memory, the mirror, "last sent" and `R` agree
    /// on every byte.
    #[test]
    fn random_rounds_with_the_compare_end_exact() {
        both_modes(|scatter| {
            let (s, mut os, ring, mut mem) = setup_mode(Mode { scatter, compare: true });
            let mut card = FakeCard::new();
            let (base, tiles) = (0x100_0000u64, 3u64);
            s.dir.add(base, tiles * TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, tiles);
            s.card_writes(base, tiles * TILE);
            let mut seed = 0xA076_1D64_78BD_642Fu64 ^ u64::from(scatter);
            let mut next = move |n: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed % n
            };
            let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            // A readback taken by one harvest and landed after the next one's sync.
            let mut late: Option<(Back, u64)> = None;
            for epoch in 2..60u64 {
                // The card writes (the batch sent after the last harvest).
                for _ in 0..next(6) {
                    let at = next(tiles * TILE - 8) as usize;
                    for b in &mut card.mirror[at..at + 1 + next(8) as usize] {
                        *b ^= 1 + next(255) as u8;
                    }
                }
                // This harvest's readback list (before its sync list).
                let back = card.read_back(&s, epoch, base, tiles * TILE);
                assert!(back.compared() && back.whole.is_empty());
                // The title stores, some over what the card wrote.
                for _ in 0..next(5) {
                    let len = if next(4) == 0 { 300 + next(400) } else { 1 + next(12) };
                    let at = next(tiles * TILE - len);
                    let bytes: Vec<u8> = (0..len).map(|_| next(256) as u8).collect();
                    os.write(base + at, &bytes);
                }
                let p = s.harvest(epoch, &mut os, &ring, &mut mem, || false);
                card.apply(&mem, &p);
                ring.lock().unwrap().landed(epoch);
                // Landings in send order: the late one first.
                if let Some((b, through)) = late.take() {
                    b.land(&s, through, &mut os);
                }
                if next(3) == 0 {
                    late = Some((back, epoch - 1));
                } else {
                    back.land(&s, epoch - 1, &mut os);
                }
            }
            if let Some((b, through)) = late.take() {
                b.land(&s, through, &mut os);
            }
            // Two quiet harvests: the landings' stores and what they dirtied.
            for epoch in 60..62 {
                let back = card.read_back(&s, epoch, base, tiles * TILE);
                let p = s.harvest(epoch, &mut os, &ring, &mut mem, || false);
                card.apply(&mem, &p);
                back.land(&s, epoch - 1, &mut os);
            }
            let p = s.harvest(62, &mut os, &ring, &mut mem, || false);
            assert!(nothing(&p), "nothing left to send, scatter {scatter}");
            for k in 0..tiles {
                let t = base + k * TILE;
                let m = (k * TILE) as usize;
                let title = os.mem.get(&t).cloned().unwrap_or_else(|| vec![0; TILE as usize]);
                assert!(card.mirror[m..m + TILE as usize] == title[..], "mirror and title memory, tile {k}, scatter {scatter}");
                assert!(s.last_sent(t).unwrap() == title, "last sent, tile {k}");
                assert!(card.settled(&s, t), "R and the mirror, tile {k}");
            }
        });
    }

    #[test]
    fn a_landing_in_freed_memory_stores_nothing() {
        let s = Spine::new(64 * TILE);
        assert_eq!(s.land(0x900_0000, &[1; 8], 0, |_, _| panic!("stored into memory nobody knows")), 0);
    }

    /// (Until 2.8b this was `a_landing_after_a_whole_resend_stores_whole`,
    /// for every entry. The copy-destination half: unchanged.)
    #[test]
    fn a_copy_destination_landing_after_a_whole_resend_stores_whole() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.forget_sent(0x100_0000, TILE, Src::Other);
        s.harvest(2, &mut os, &ring, &mut mem, || false);
        let n = s.land_as(Landed::CopyDest, 0x100_0000, &[0; 16], 1, |_, _| {});
        assert_eq!(n, Landing { stored: 16, no_sent: 0, whole_undo: 0 }, "the limit: whole");
    }

    /// The written-entry half (2.8b, re-pointed; for the PM to confirm): a
    /// later harvest sent the tile whole, so nothing tells the card's bytes
    /// from stale ones. Nothing is stored, the bytes are counted, and what
    /// the title wrote meanwhile is kept.
    #[test]
    fn a_written_landing_after_a_whole_resend_stores_nothing() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        // A batch's results, read back before the tile is forgotten and resent.
        mirror[4] = 9;
        let back = mirror[..16].to_vec();
        s.forget_sent(0x100_0000, TILE, Src::Other);
        os.write(0x100_0000 + 8, &[7; 4]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        let n = s.land_as(Landed::Written, 0x100_0000, &back, 1, |_, _| panic!("a written entry stored whole"));
        assert_eq!(n, Landing { stored: 0, no_sent: 0, whole_undo: 16 }, "nothing stored, counted");
        assert_eq!(os.mem[&0x100_0000][8..12], [7; 4], "the title's store meanwhile is kept");
        assert_eq!(mirror[..TILE as usize], os.mem[&0x100_0000][..], "title memory is the truth, and the mirror has it");
        assert!(nothing(&s.harvest(3, &mut os, &ring, &mut mem, || false)));
    }

    /// (Until 2.8b this was
    /// `a_landing_where_no_last_sent_is_kept_stores_everything`, for every
    /// entry. The copy-destination half: unchanged.)
    #[test]
    fn a_copy_destination_landing_where_no_last_sent_is_kept_stores_everything() {
        let s = Spine::new(64 * TILE);
        s.dir.add(0x100_0000, 2 * TILE, RegionKind::Watched).unwrap();
        let mut got = Vec::new();
        let n = s.land_as(Landed::CopyDest, 0x100_0000 + TILE - 8, &[1; 16], 0, |a, b| got.push((a, b.len())));
        assert_eq!(n, Landing { stored: 16, no_sent: 0, whole_undo: 0 });
        // (With shards the tiles go descending, 2.8i: the split is what counts.)
        got.sort_unstable();
        assert_eq!(got, vec![(0x100_0000 + TILE - 8, 8), (0x100_0000 + TILE, 8)], "split at the tile");
    }

    /// The written-entry half (2.8b, re-pointed; for the PM to confirm): no
    /// "last sent" on the tile (never told card-written; told, with its first
    /// whole send still to come; forgotten). Nothing is stored, the bytes
    /// are counted, the title's bytes stay, and the tile goes up from them.
    #[test]
    fn a_written_landing_where_no_last_sent_is_kept_stores_nothing() {
        // Never told card-written.
        let s = Spine::new(64 * TILE);
        s.dir.add(0x100_0000, 2 * TILE, RegionKind::Watched).unwrap();
        let n = s.land_as(Landed::Written, 0x100_0000 + TILE - 8, &[1; 16], 0, |_, _| panic!("a written entry stored whole"));
        assert_eq!(n, Landing { stored: 0, no_sent: 16, whole_undo: 0 });
        // A card tile whose "last sent" was dropped (a refused readback did
        // this to ~10,000 tiles a second in run r4), with a title store made
        // since the snapshot.
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        mirror[4] = 9;
        let back = mirror[..TILE as usize].to_vec();
        os.write(0x100_0000 + 8, &[7; 4]);
        s.forget_sent(0x100_0000, TILE, Src::Other);
        let n = s.land_as(Landed::Written, 0x100_0000, &back, 1, |_, _| panic!("a written entry stored whole"));
        assert_eq!(n, Landing { stored: 0, no_sent: TILE, whole_undo: 0 }, "nothing stored, counted");
        assert_eq!(os.mem[&0x100_0000][8..12], [7; 4], "the title's store is not rolled back");
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.counts.card_first, 1, "the tile goes up whole from title memory");
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[..TILE as usize], os.mem[&0x100_0000][..]);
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
        both_modes(a_full_ring_puts_the_rest_back_in);
    }

    fn a_full_ring_puts_the_rest_back_in(scatter: bool) {
        let s = Spine::new(64 * TILE);
        s.set_scatter(scatter);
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
        let asked = std::sync::atomic::AtomicU32::new(0);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || {
            asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            false
        });
        assert_eq!(p.copies.len(), 1, "one part fits");
        assert_eq!(asked.load(std::sync::atomic::Ordering::Relaxed), 1, "asked once, not once per tile");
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
        // (The hand-over is one for the process: one test at a time on it.)
        let _alone = super::super::narrow::HAND_TEST.lock().unwrap_or_else(|e| e.into_inner());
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

    /// A harvest of a card tile in both modes: the same bytes reach the mirror.
    fn card_tile(scatter: bool) -> (Spine, FakeOs, Mutex<Ring>, Vec<u8>, Vec<u8>, u64) {
        let (s, mut os, ring, mut mem) = setup_in(scatter);
        let mut mirror = vec![0u8; 64 * TILE as usize];
        let at = 0x100_0000u64;
        s.dir.add(at, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(at, TILE);
        os.write(at, &[0x11; 8192]);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!((p.copies.len(), p.records()), (1, 0), "the first whole send is a copy");
        apply(&mut mirror, &mem, &p);
        (s, os, ring, mem, mirror, at)
    }

    /// The mixed dword: the card changed bytes 0-1 of a dword (in the
    /// mirror, not landed), the title bytes 2-3 of it: both survive.
    #[test]
    fn a_mixed_dword_keeps_the_cards_bytes() {
        both_modes(|scatter| {
            let (s, mut os, ring, mut mem, mut mirror, at) = card_tile(scatter);
            mirror[100..102].copy_from_slice(&[0xC1, 0xC2]);
            os.write(at + 102, &[0x71, 0x72]);
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            if scatter {
                assert!(p.copies.is_empty());
                assert_eq!(records_of(&mem, &p), vec![(100, 0b1100, 0x7271_0000)]);
            } else {
                assert_eq!(p.copies.iter().map(|c| (c.mirror, c.len)).collect::<Vec<_>>(), vec![(102, 2)]);
            }
            apply(&mut mirror, &mem, &p);
            assert_eq!(mirror[96..108], [0x11, 0x11, 0x11, 0x11, 0xC1, 0xC2, 0x71, 0x72, 0x11, 0x11, 0x11, 0x11]);
        });
    }

    /// A run across dwords and across a 4 KiB part: exactly its bytes, with
    /// the card's bytes on either side of it kept.
    #[test]
    fn a_run_across_a_dword_and_a_part_is_exact() {
        both_modes(|scatter| {
            let (s, mut os, ring, mut mem, mut mirror, at) = card_tile(scatter);
            mirror[4092] = 0xC1;
            mirror[4099] = 0xC2;
            os.write(at + 4093, &[1, 2, 3, 4, 5, 6]);
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            if scatter {
                assert!(p.copies.is_empty());
                assert_eq!(records_of(&mem, &p), vec![(4092, 0b1110, 0x0302_0100), (4096, 0b0111, 0x0006_0504)]);
            } else {
                assert_eq!(p.copies.iter().map(|c| (c.mirror, c.len)).collect::<Vec<_>>(), vec![(4093, 6)]);
            }
            apply(&mut mirror, &mem, &p);
            assert_eq!(mirror[4088..4104], [0x11, 0x11, 0x11, 0x11, 0xC1, 1, 2, 3, 4, 5, 6, 0xC2, 0x11, 0x11, 0x11, 0x11]);
            assert!(nothing(&s.harvest(3, &mut os, &ring, &mut mem, || false)));
        });
    }

    /// A run of over 256 bytes stays a copy; a short run in the dword where
    /// it ends is a record applied after it; the card's byte between them
    /// is kept.
    #[test]
    fn a_long_run_and_a_short_run_share_a_dword() {
        both_modes(|scatter| {
            let (s, mut os, ring, mut mem, mut mirror, at) = card_tile(scatter);
            // The long run is bytes 1000..1301, the short one 1302..1304; byte 1301 is the card's.
            mirror[1301] = 0xC1;
            os.write(at + 1000, &[0x22; 301]);
            os.write(at + 1302, &[0x33, 0x34]);
            // And 256 bytes exactly: the longest run that is records.
            os.write(at + 2000, &[0x44; 256]);
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            let copies: Vec<(u64, u64)> = p.copies.iter().map(|c| (c.mirror, c.len)).collect();
            if scatter {
                assert_eq!(copies, vec![(1000, 301)]);
                let r = records_of(&mem, &p);
                assert_eq!(r[0], (1300, 0b1100, 0x3433_0000));
                assert_eq!(r.len(), 1 + 64);
            } else {
                assert_eq!(copies, vec![(1000, 301), (1302, 2), (2000, 256)]);
            }
            assert_eq!(p.counts.runs, [1, 0, 0, 1, 1], "runs are counted alike in both modes");
            apply(&mut mirror, &mem, &p);
            let mut want = vec![0x11u8; 4096];
            want[1000..1301].fill(0x22);
            want[1301] = 0xC1;
            want[1302..1304].copy_from_slice(&[0x33, 0x34]);
            want[2000..2256].fill(0x44);
            assert!(mirror[..4096] == want[..]);
            // The landing of the card's byte, then a put-back of a later harvest: all as with copies.
            os.write(at + 1000, &[0x55; 301]);
            os.write(at + 1302, &[0x56]);
            let lost = s.harvest(3, &mut os, &ring, &mut mem, || false);
            s.put_back(&lost);
            let p = s.harvest(4, &mut os, &ring, &mut mem, || false);
            assert_eq!((p.copies.len() as u64, p.records()), if scatter { (1, 1) } else { (2, 0) }, "the same runs again");
            apply(&mut mirror, &mem, &p);
            want[1000..1301].fill(0x55);
            want[1302] = 0x56;
            assert!(mirror[..4096] == want[..]);
        });
    }

    /// Two regions a window apart: tiles `a` (mirror 0) and `b` (mirror
    /// 1 GiB), `tiles` tiles each, bound, card-written, first sends applied.
    #[allow(clippy::type_complexity)]
    fn two_windows(scatter: bool, tiles: u64) -> (Spine, FakeOs, Mutex<Ring>, Vec<u8>, Sparse, u64, u64) {
        const G: u64 = 1 << 30;
        let s = Spine::new(4 * G);
        s.set_scatter(scatter);
        let (mut os, ring, mut mem) = (FakeOs::default(), Mutex::new(Ring::new(64 * TILE)), vec![0; 64 * TILE as usize]);
        let (a, filler, b) = (0x100_0000u64, 0x10_0000_0000u64, 0x20_0000_0000u64);
        s.dir.add(a, tiles * TILE, RegionKind::Watched).unwrap();
        s.dir.add(filler, G - tiles * TILE, RegionKind::Watched).unwrap();
        s.dir.add(b, tiles * TILE, RegionKind::Watched).unwrap();
        assert_eq!((s.dir.mirror_of(a), s.dir.mirror_of(b)), (Some(0), Some(G)));
        s.dir.bind_mark(0, tiles);
        s.dir.bind_mark(G / TILE, tiles);
        for t in [a, b] {
            s.card_writes(t, tiles * TILE);
            for k in 0..tiles {
                os.write(t + k * TILE, &[0x11; 64]);
            }
        }
        let mut mirror = Sparse::default();
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.copies.len() as u64, 2 * tiles);
        mirror.apply(&mem, &p);
        ring.lock().unwrap().landed(1);
        (s, os, ring, mem, mirror, a, b)
    }

    /// Tiles in two 1 GiB windows of the mirror: one piece of records each,
    /// indexed from its window.
    #[test]
    fn records_of_two_windows_go_as_two_pieces() {
        const G: u64 = 1 << 30;
        let (s, mut os, ring, mut mem, mut mirror, a, b) = two_windows(true, 2);
        mirror.set(G + TILE + 8, &[0xC1]);
        os.write(a + 4, &[1, 2, 3, 4]);
        os.write(b + 5, &[7]);
        os.write(b + TILE + 9, &[8, 9]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(p.copies.is_empty());
        let mut pieces: Vec<(u64, u32)> = p.scatter.iter().map(|x| (x.window, x.count)).collect();
        pieces.sort_unstable();
        assert_eq!(pieces, vec![(0, 1), (G, 2)]);
        let mut r = records_of(&mem, &p);
        r.sort_unstable();
        assert_eq!(r, vec![(4, 15, 0x0403_0201), (G + 4, 0b0010, 0x0700), (G + TILE + 8, 0b0110, 0x0009_0800)]);
        mirror.apply(&mem, &p);
        assert_eq!(mirror.get(4, 4), [1, 2, 3, 4]);
        assert_eq!(mirror.get(G + 4, 4), [0x11, 7, 0x11, 0x11]);
        assert_eq!(mirror.get(G + TILE + 8, 4), [0xC1, 8, 9, 0x11]);
        // The buffers are kept and emptied: the next harvest sends only its own.
        os.write(b + 6, &[5]);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(records_of(&mem, &p), vec![(G + 4, 0b0100, 0x0005_0000)]);
    }

    /// No ring room for the records of a tile: that tile is put back whole
    /// (its long run's copy too, "last sent" untouched), tiles before it go,
    /// and the next harvest sends exactly its runs.
    #[test]
    fn a_tile_whose_records_find_no_room_is_put_back_whole() {
        const G: u64 = 1 << 30;
        let (s, mut os, _, _, mut mirror, a, b) = two_windows(true, 2);
        // Every tile: a long run (300 bytes) and 40 one-byte runs; the card's bytes between them.
        let tiles = [a, a + TILE, b, b + TILE];
        let write = |os: &mut FakeOs, v: u8| {
            for t in tiles {
                os.write(t + 1000, &[v; 300]);
                for k in 0..40 {
                    os.write(t + 4096 + 8 * k, &[v]);
                }
            }
        };
        for m in [0, TILE, G, G + TILE] {
            mirror.set(m + 4097, &[0xC1; 7]);
        }
        write(&mut os, 0x22);
        // Room for two tiles' long runs (304 bytes each) and, twice over, their 320 bytes of
        // records; the third tile's records are refused.
        let (ring, mut mem) = (Mutex::new(Ring::new(2 * 304 + 2 * 640 + 16)), vec![0; 4096]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.copies.iter().map(|c| c.mirror).collect::<Vec<_>>(), vec![1000, TILE + 1000]);
        assert_eq!(p.scatter, vec![ScatterPiece { window: 0, ring: p.scatter[0].ring, count: 80 }]);
        assert_eq!(p.touched, vec![a, a + TILE]);
        assert_eq!(p.counts.ring_full, 2);
        assert_eq!([a, a + TILE, b, b + TILE].map(|t| s.is_forced(t)), [false, false, true, true]);
        mirror.apply(&mem, &p);
        assert_eq!(mirror.get(G + 1000, 4), [0; 4], "nothing of a tile put back was sent");
        // The next harvest (room now) sends exactly the two tiles' runs.
        let (ring, mut mem) = (Mutex::new(Ring::new(TILE)), vec![0; TILE as usize]);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.copies.iter().map(|c| (c.mirror, c.len)).collect::<Vec<_>>(), vec![(G + 1000, 300), (G + TILE + 1000, 300)]);
        assert_eq!(p.scatter.iter().map(|x| (x.window, x.count)).collect::<Vec<_>>(), vec![(G, 80)]);
        mirror.apply(&mem, &p);
        for m in [0, TILE, G, G + TILE] {
            assert_eq!(mirror.get(m + 1000, 300), [0x22; 300]);
            assert_eq!(mirror.get(m + 4096, 16), [0x22, 0xC1, 0xC1, 0xC1, 0xC1, 0xC1, 0xC1, 0xC1, 0x22, 0, 0, 0, 0, 0, 0, 0]);
        }
        assert!(nothing(&s.harvest(4, &mut os, &ring, &mut mem, || false)));
    }

    /// The ring has no room for one window's records when they are placed:
    /// exactly that window's tiles are put back as a lost plan's are (their
    /// "last sent" of this harvest undone, forced, their long runs' copies
    /// taken out of the plan), the other window's go, and the next harvest
    /// sends exactly the same runs again.
    #[test]
    fn a_window_whose_records_find_no_room_puts_exactly_its_tiles_back() {
        const G: u64 = 1 << 30;
        let (s, mut os, ring, mut mem, mut mirror, a, b) = two_windows(true, 2);
        // The card's bytes (not landed) beside the title's in every tile.
        for m in [0, TILE, G, G + TILE] {
            mirror.set(m + 21, &[0xC1]);
            mirror.set(m + 999, &[0xC2]);
        }
        for t in [a, a + TILE, b, b + TILE] {
            os.write(t + 20, &[0x21]);
            os.write(t + 22, &[0x22, 0x23]);
            os.write(t + 1000, &[0x33; 300]);
        }
        ring.lock().unwrap().refuse_place = true;
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        // The first window placed is refused: whichever it is, the other goes.
        assert_eq!(p.scatter.len(), 1);
        let (went, lost) = if p.scatter[0].window == 0 { ((a, 0), (b, G)) } else { ((b, G), (a, 0)) };
        assert_eq!(p.scatter[0].count, 2, "one dword a tile");
        assert_eq!(p.copies.iter().map(|c| (c.mirror, c.len)).collect::<Vec<_>>(), vec![(went.1 + 1000, 300), (went.1 + TILE + 1000, 300)]);
        assert_eq!(p.touched, vec![went.0, went.0 + TILE]);
        assert_eq!(p.counts.ring_full, 2);
        assert!(s.is_forced(lost.0) && s.is_forced(lost.0 + TILE) && !s.is_forced(went.0) && !s.is_forced(went.0 + TILE));
        mirror.apply(&mem, &p);
        assert_eq!(mirror.get(lost.1 + 20, 4), [0x11, 0xC1, 0x11, 0x11], "nothing of the lost window's tiles was sent");
        assert_eq!(mirror.get(lost.1 + 1000, 2), [0, 0]);
        // The title writes one more byte there; the next harvest sends the same runs and it.
        os.write(lost.0 + 40, &[0x44]);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.copies.iter().map(|c| (c.mirror, c.len)).collect::<Vec<_>>(), vec![(lost.1 + 1000, 300), (lost.1 + TILE + 1000, 300)]);
        let mut r = records_of(&mem, &p);
        r.sort_unstable();
        assert_eq!(
            r,
            vec![
                (lost.1 + 20, 0b1101, 0x2322_0021),
                (lost.1 + 40, 0b0001, 0x44),
                (lost.1 + TILE + 20, 0b1101, 0x2322_0021),
            ],
            "exact runs again, not the tiles whole"
        );
        mirror.apply(&mem, &p);
        for m in [0, TILE, G, G + TILE] {
            assert_eq!(mirror.get(m + 20, 4), [0x21, 0xC1, 0x22, 0x23]);
            assert_eq!(mirror.get(m + 999, 2), [0xC2, 0x33]);
            assert_eq!(mirror.get(m + 1000, 300), [0x33; 300]);
        }
        assert!(nothing(&s.harvest(4, &mut os, &ring, &mut mem, || false)));
    }

    /// Many rounds of title stores (short and long runs), card stores to
    /// other bytes of the same dwords and tiles (in the mirror only), lost
    /// plans and full rings, in both modes: the mirror ends as the title's
    /// bytes with the card's kept, byte for byte.
    #[test]
    fn random_rounds_end_with_an_exact_mirror() {
        both_modes(|scatter| {
            const G: u64 = 1 << 30;
            const TILES: u64 = 3;
            let (s, mut os, _, _, mut mirror, a, b) = two_windows(scatter, TILES);
            let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ u64::from(scatter);
            let mut next = move |n: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed % n
            };
            // The card's bytes: the first two of every 16 (the title never stores there).
            let cards = |off: u64| off % 16 < 2;
            let place = |k: u64| if k < TILES { (a + k * TILE, k * TILE) } else { (b + (k - TILES) * TILE, G + (k - TILES) * TILE) };
            let mut card_model: HashMap<u64, u8> = HashMap::new();
            let (mut sent_records, mut put_backs, mut ring_fulls) = (0, 0, 0);
            for round in 2..150u64 {
                for _ in 0..next(4) {
                    let (title, m) = place(next(2 * TILES));
                    for _ in 0..1 + next(60) {
                        let len = match next(40) {
                            0 => 257 + next(600),
                            1..=4 => 5 + next(60),
                            _ => 1 + next(4),
                        };
                        let off = next(TILE - len);
                        for o in off..off + len {
                            if !cards(o) {
                                os.write(title + o, &[next(256) as u8]);
                            }
                        }
                    }
                    for _ in 0..next(20) {
                        let off = next(TILE / 16) * 16 + next(2);
                        let v = next(256) as u8;
                        mirror.set(m + off, &[v]);
                        card_model.insert(m + off, v);
                    }
                }
                // Some rounds with a ring too small for everything.
                let size = if next(5) == 0 { 16 * (1 + next(200)) } else { 8 * TILE };
                let (ring, mut mem) = (Mutex::new(Ring::new(size)), vec![0; size as usize]);
                let p = s.harvest(round, &mut os, &ring, &mut mem, || false);
                ring_fulls += p.counts.ring_full;
                if next(6) == 0 {
                    s.put_back(&p);
                    put_backs += 1;
                } else {
                    sent_records += p.records();
                    mirror.apply(&mem, &p);
                }
            }
            // What is still put back goes up (a few harvests: a ring's room each).
            for e in 1000..1010 {
                let (ring, mut mem) = (Mutex::new(Ring::new(8 * TILE)), vec![0; 8 * TILE as usize]);
                let p = s.harvest(e, &mut os, &ring, &mut mem, || false);
                mirror.apply(&mem, &p);
            }
            let (ring, mut mem) = (Mutex::new(Ring::new(8 * TILE)), vec![0; 8 * TILE as usize]);
            assert!(nothing(&s.harvest(1010, &mut os, &ring, &mut mem, || false)));
            assert!(put_backs > 5 && ring_fulls > 5 && (sent_records > 1000) == scatter, "{put_backs} {ring_fulls} {sent_records}");
            for k in 0..2 * TILES {
                let (title, m) = place(k);
                let got = mirror.get(m, TILE);
                let mut want = os.mem[&title].clone();
                for (o, w) in want.iter_mut().enumerate() {
                    if let Some(&v) = card_model.get(&(m + o as u64)) {
                        *w = v;
                    }
                }
                assert!(got == want, "tile {k} (scatter {scatter}): first difference at {:?}", (0..TILE as usize).find(|&i| got[i] != want[i]));
            }
        });
    }

    /// A tile visit's undo bytes live in one allocation and come back run by run.
    #[test]
    fn an_undo_entry_holds_a_visits_runs() {
        let runs = [(0usize, 1usize), (7, 300), (65_000, 65_536)];
        let mut u = Undo::new(9, &runs);
        let capacity = u.old.capacity();
        for &(a, b) in &runs {
            u.push(a, &vec![a as u8 + 1; b - a]);
        }
        assert_eq!(u.old.capacity(), capacity, "sized once");
        let got: Vec<(usize, Vec<u8>)> = u.runs().map(|(at, old)| (at, old.to_vec())).collect();
        assert_eq!(got, vec![(0, vec![1]), (7, vec![8; 293]), (65_000, vec![233; 536])]);
        // A whole tile is one run.
        let mut u = Undo::new(1, &[(0, TILE as usize)]);
        u.push(0, &vec![5; TILE as usize]);
        assert_eq!(u.runs().map(|(at, old)| (at, old.len())).collect::<Vec<_>>(), vec![(0, TILE as usize)]);
        assert_eq!(Undo::whole(3).runs().count(), 0);
    }

    /// Promised room is there when its pieces are placed, whatever was
    /// handed out between, and across the ring's end.
    #[test]
    fn promised_ring_room_is_always_placed() {
        let mut seed = 0x1234_5678_9ABC_DEFFu64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut r = Ring::new(4096);
        let mut refused = 0;
        for epoch in 1..2000u64 {
            let mut promised = Vec::new();
            for _ in 0..next(6) {
                let len = 16 * (1 + next(40));
                if next(2) == 0 {
                    if r.reserve(len) {
                        promised.push(len);
                    } else {
                        refused += 1;
                    }
                } else {
                    let _ = r.alloc(len - next(16));
                }
                // A promise grown, as a window's is tile by tile.
                if let Some(p) = promised.last_mut()
                    && next(3) == 0
                    && r.reserve(32)
                {
                    *p += 32;
                }
            }
            for len in promised {
                let at = r.place(len).expect("promised room");
                assert!(at + len <= 4096);
            }
            assert!(r.used() <= 4096);
            r.close(epoch);
            if next(3) != 0 {
                r.landed(epoch - next(2));
            }
        }
        assert!(refused > 50, "the ring was full at times: {refused}");
        // A promise that cannot be kept twice over is refused; without one, the room is there.
        let mut r = Ring::new(160);
        assert!(!r.reserve(96) && r.reserve(80));
        assert_eq!(r.alloc(16), None, "promised room is left alone");
        r.unreserve(80);
        assert_eq!(r.alloc(160), Some(0));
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
