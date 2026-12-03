//! A host heap's per-slot bookkeeping, without the host: what each slot was
//! made from and is known to show, the slot sets, the record-key cache's
//! table, and the part of a make that is ours alone (a record seen before:
//! one look-up and one descriptor copy; a null; a record with no view). The
//! host writes themselves go through [`HostWrite`] (`host.rs` gives the
//! device's; a test gives plain stores), so this part is tested and
//! **measured natively** (`benchmark_slot_bookkeeping`, an ignored release
//! benchmark).
//!
//! What holds here (the design panel's list for the descriptor sync):
//! - Every host write of a slot is made with its **stripe's lock** held
//!   ([`Session::begin`], [`Book::lock`] for the eviction's nulls), and
//!   stores what the slot then shows under that lock: a typed null's code
//!   and strides word, or unknown for anything else (a view copied from
//!   the key cache, a make in place, an evicted texture's null). A null is
//!   skipped only on an exact match of both.
//! - The slot sets are changed by atomic and / or only (`heap::Slots`);
//!   `evicted` is also put outside the lock (the eviction's waiting slots).
//! - A cached view is copied under its cache shard's lock, or from the
//!   memo with the shard's generation read before and after the copy
//!   (`round::KeyTable::peek`); cache entries are keyed by heap kind and
//!   stamped with the regions epoch read before the mirror was looked up.
//! - A slot that shows a view made of a mirror place is flagged
//!   ([`Book::stale_mirror`]): when a region left the directory since the
//!   last look, every such slot is made again whatever its key (a title
//!   address may have come back at another mirror place, and the record's
//!   key does not say so).
//! - No locked instruction lies between two slots' host writes of a job
//!   (they are streaming stores); the job's thread fences before its job
//!   is counted done (`sync::Fence`, a drop guard), so before the round's
//!   join lets the harvest go on.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::heap::Slots;
use super::round::{self, Cached, KeyTable, NullKind, TextureMark};

/// The host writes of a make (one slot each).
pub(crate) trait HostWrite {
    /// Copies the descriptor in slot `from` of the key cache's own heap to
    /// host slot `to` (called under the cache shard's lock).
    fn copy(&self, to: u32, from: u32);
    /// Writes the typed null `kind` into host slot `to`.
    fn null(&self, to: u32, kind: NullKind);
    /// Writes the strides word of slot `to` (view heaps).
    fn stride(&self, to: u32, word: u32);
    /// Slot `index` keeps a texture and was looked at again: still wanted.
    fn touch(&self, index: u32);
    /// Slot `index` keeps a texture and no longer shows it.
    fn unkeep(&self, index: u32);
    /// A made texture view of record `key` found in the key cache: if the
    /// record still names a view (its resource object was not released
    /// since: `record::gone_for_good`) and the host texture with
    /// `mark.serial` is still the one 2.5 holds (not let go), copies slot
    /// `from` of the key cache's heap to host slot `to`, has the slot keep
    /// that texture (`mark`'s kind and dimension) and touches it; else
    /// writes nothing. Whether it was shown. Called under the cache shard's
    /// lock, with the texture held over the copy and the keep, so 2.5
    /// cannot let it go before the slot has its serial (its sweep lets go
    /// only what nothing else holds).
    fn show_texture(&self, to: u32, from: u32, key: u64, mark: TextureMark) -> bool;
}

impl<T: HostWrite> HostWrite for &T {
    fn copy(&self, to: u32, from: u32) {
        (**self).copy(to, from);
    }
    fn null(&self, to: u32, kind: NullKind) {
        (**self).null(to, kind);
    }
    fn stride(&self, to: u32, word: u32) {
        (**self).stride(to, word);
    }
    fn touch(&self, index: u32) {
        (**self).touch(index);
    }
    fn unkeep(&self, index: u32) {
        (**self).unkeep(index);
    }
    fn show_texture(&self, to: u32, from: u32, key: u64, mark: TextureMark) -> bool {
        (**self).show_texture(to, from, key, mark)
    }
}

/// A texture view's host texture as the plan path found it (texture views
/// on; `texture::resolve`): `T` is what the slot then keeps.
pub(crate) enum Resolved<T> {
    /// Made (or there already) and showable: its serial.
    Ready(T, u32),
    /// A filled texture whose first upload is not recorded yet (its serial):
    /// the slot is null until it is. **Never cached.**
    Waiting(u64),
    /// No host copy (refused, past the room, unknown resource).
    No,
}

/// What the plan path of a texture view came to (the caller notes the slot's
/// sets and what it keeps).
pub(crate) enum TextureMade<T> {
    /// The view was written: the slot shows `T` and must keep it.
    Shown(T),
    /// Null, waiting for the first upload of the texture with this serial.
    Waiting(u64),
    /// Null: no host copy, or no view could be made of it.
    Null,
}

/// Slots of a heap share a lock by **stripe**: `1 << STRIPE_BITS` slots in
/// a row, one lock (stripes share the [`LOCKS`] locks). Whoever makes a slot
/// holds its stripe's lock, and a job that makes slots in a row takes it
/// once for the row ([`Session`]), not once a slot.
const STRIPE_BITS: u32 = 10;
const LOCKS: usize = 512;

/// A lock on cache lines of its own: the jobs of a round take different
/// stripes' locks at the same time, and a lock's line must not be another's.
#[repr(align(128))]
struct Stripe(Mutex<()>);

/// One make in this many is timed (per-class thread ns, [`MAKE_NS`]; what
/// is added is the timed makes' time times this). Two clock reads a make
/// were a fifth of a cache hit's cost.
const TIMED: u32 = 8;

/// A job's counts, added to the statics once, when its [`Session`] ends
/// (the pool's threads shared the statics' cache lines: a locked add or
/// three a slot, each a line passed between cores).
#[derive(Default)]
pub(crate) struct Tally {
    pub kinds: [u64; 10],
    pub make_ns: [u64; 12],
    pub none: [u64; 4],
    pub stats: [u64; 8],
    pub unmirrored_hits: u64,
}

impl Tally {
    fn flush(&mut self) {
        let add = |to: &[AtomicU64], from: &mut [u64]| {
            for (to, from) in to.iter().zip(from) {
                if *from != 0 {
                    to.fetch_add(std::mem::take(from), Ordering::Relaxed);
                }
            }
        };
        add(&KINDS, &mut self.kinds);
        add(&MAKE_NS, &mut self.make_ns);
        add(&NONE, &mut self.none);
        add(&STATS, &mut self.stats);
        add(std::slice::from_ref(&UNMIRRORED_HITS), std::slice::from_mut(&mut self.unmirrored_hits));
    }
}

/// Counters of the descriptor line (since the last line): slots made by
/// plan kind, and views off their element.
pub(crate) static KINDS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// Thread nanoseconds of the makes, since the start: by plan kind as
/// [`KINDS`] (slots 0-8, the plan path), and slot [`HIT`] the makes that
/// were one copy from the record-key cache.
pub(crate) static MAKE_NS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
pub(crate) const HIT: usize = 9;
/// [`MAKE_NS`]: the makes that were one copy of a made texture view from the
/// record-key cache (with the texture's serial checked and kept).
pub(crate) const TEXTURE_HIT: usize = 11;
/// [`MAKE_NS`]: the makes that were a null known by the record's key (the
/// key cache's nulls and texture nulls, and keys known unmirrored).
pub(crate) const NULL_HIT: usize = 10;

/// "made: none" split, since the start: the slot held data (key 0), a view
/// that is gone (stale), a view of the other heap kind (the last two: plan
/// path only, the first time a key is seen); and null makes of any kind
/// (none, refused, texture not shown, unmirrored) whose slot already showed
/// exactly that null and strides word: **not written**.
pub(crate) static NONE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
pub(crate) const NONE_KEY0: usize = 0;
pub(crate) const NONE_STALE: usize = 1;
pub(crate) const NONE_WRONG_KIND: usize = 2;
pub(crate) const NULL_ALREADY: usize = 3;

/// Slots made null from a record key known to be unmirrored (no plan, no
/// mirror look-up), since the start.
pub(crate) static UNMIRRORED_HITS: AtomicU64 = AtomicU64::new(0);

/// The key cache's counters since the start: view hits (one copy), views
/// put (made once into the cache), null hits, texture-null hits, nulls put;
/// made texture views: hits (one copy, the texture kept), puts (made into
/// the cache: the first sight of a record on a texture, or one made again),
/// and stale entries found (the texture let go or made again since).
pub(crate) static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
pub(crate) const VIEW_HITS: usize = 0;
pub(crate) const VIEW_PUTS: usize = 1;
pub(crate) const NULL_HITS: usize = 2;
pub(crate) const TEXTURE_HITS: usize = 3;
pub(crate) const NULL_PUTS: usize = 4;
pub(crate) const TEXTURE_VIEW_HITS: usize = 5;
pub(crate) const TEXTURE_VIEW_PUTS: usize = 6;
pub(crate) const TEXTURE_VIEW_STALE: usize = 7;

pub(crate) struct Book {
    /// Title slots that have host slots.
    pub count: u32,
    pub sampler: bool,
    /// The record key (`record::key_of`) each slot was last made from; 0:
    /// null. What the diff worker compares a record against.
    made: Box<[AtomicU64]>,
    /// What each host slot is known to show: [`round::UNKNOWN`], or a typed
    /// null with its strides word ([`round::shown`]). Written under the
    /// slot's stripe lock by every host write: a write that is not such a
    /// null stores unknown.
    shown: Box<[AtomicU64]>,
    locks: Box<[Stripe]>,
    /// Slots left null because their memory is not in the mirror yet, and
    /// slots showing a texture (or waiting for one): made again when the
    /// mirror or 2.5 can make them.
    pub unmirrored: Slots,
    /// Slots null for want of a host texture (refused, past the room).
    pub textures: Slots,
    /// Slots written null because their texture was let go: made again when
    /// asked for (the title re-creates most views every frame).
    pub evicted: Slots,
    /// Slots that keep an object, so a slot that keeps none skips its lock.
    pub keeping: Slots,
    /// Slots a round was to make whatever their key (retried, ready,
    /// retextured, a stale mirror view) and did not get done (a job that
    /// panicked): made by the next harvest's sync.
    pub redo: Slots,
    /// Per slot: non-zero while it shows a view made of a mirror place (a
    /// constant buffer or buffer view). Stored under the slot's stripe lock
    /// by a plain store (no locked instruction between two slots' host
    /// writes), and only when it changes.
    mirror: Box<[std::sync::atomic::AtomicU8]>,
    /// The regions epoch at the last [`stale_mirror`](Self::stale_mirror).
    regions_seen: AtomicU64,
    /// Record keys found unmirrored, until something becomes locatable.
    pub unmirrored_keys: round::UnmirroredKeys,
    /// Host results by record key (`super::fast` has its heap); none: no
    /// key cache (its heap could not be made).
    pub table: Option<KeyTable>,
    /// The regions epoch the key cache's views are held to
    /// (`memory::REGIONS_EPOCH`; a test's own).
    regions: &'static AtomicU64,
}

impl Book {
    /// A book of `count` slots, every one showing unknown; `cache`: slots of
    /// the key cache's own heap (0: no key cache).
    pub fn new(count: u32, sampler: bool, cache: u32) -> Book {
        Book {
            count,
            sampler,
            made: (0..count).map(|_| AtomicU64::new(0)).collect(),
            shown: (0..count).map(|_| AtomicU64::new(round::UNKNOWN)).collect(),
            locks: (0..LOCKS).map(|_| Stripe(Mutex::new(()))).collect(),
            unmirrored: Slots::new(count as usize),
            textures: Slots::new(count as usize),
            evicted: Slots::new(count as usize),
            keeping: Slots::new(count as usize),
            redo: Slots::new(count as usize),
            mirror: (0..count).map(|_| std::sync::atomic::AtomicU8::new(0)).collect(),
            regions_seen: AtomicU64::new(crate::memory::REGIONS_EPOCH.load(Ordering::Acquire)),
            unmirrored_keys: round::UnmirroredKeys::new(),
            table: (cache > 0).then(|| KeyTable::new(cache)),
            regions: &crate::memory::REGIONS_EPOCH,
        }
    }

    /// Notes whether slot `index` shows a view made of a mirror place (under
    /// its stripe's lock).
    pub fn set_mirror(&self, index: u32, on: bool) {
        if let Some(m) = self.mirror.get(index as usize)
            && (m.load(Ordering::Relaxed) != 0) != on
        {
            m.store(u8::from(on), Ordering::Relaxed);
        }
    }

    /// The slots to make again whatever their key because a region left the
    /// directory since the last call (`memory::REGIONS_EPOCH` moved): every
    /// slot that shows a view made of a mirror place. A record's key is its
    /// title address and shape; a freed block's address can come back in a
    /// region with another mirror place, and a slot written again with the
    /// same record would otherwise keep its view of the old place (the
    /// same-key shortcut of the makes, and the compare never lists it).
    /// Empty when no region left (the house: 0 moves in 300 s, run
    /// s28b-r5-desc2). The harvest's sync asks once a round and makes them
    /// with `force`; the key cache has dropped its views by the same epoch.
    pub fn stale_mirror(&self) -> Vec<u32> {
        let now = self.regions.load(Ordering::Acquire);
        if self.regions_seen.swap(now, Ordering::AcqRel) == now {
            return Vec::new();
        }
        self.mirror.iter().enumerate().filter(|(_, m)| m.load(Ordering::Relaxed) != 0).map(|(i, _)| i as u32).collect()
    }

    /// Every slot shows `shows` (the heap was filled with that null).
    pub fn show_all(&self, shows: u64) {
        for s in self.shown.iter() {
            s.store(shows, Ordering::Relaxed);
        }
    }

    /// The key slot `index` was last made from (0: null), without its lock.
    pub fn made_key(&self, index: u32) -> u64 {
        self.made.get(index as usize).map_or(0, |k| k.load(Ordering::Acquire))
    }

    /// Which lock slot `index`'s stripe has.
    fn stripe(index: u32) -> usize {
        (index >> STRIPE_BITS) as usize % LOCKS
    }

    /// The lock of slot `index`'s stripe: held by whoever makes it (one
    /// make outside a [`Session`]: `evict_textures`).
    pub fn lock(&self, index: u32) -> std::sync::MutexGuard<'_, ()> {
        self.locks[Self::stripe(index)].0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Notes what slot `index` shows now (under its stripe's lock).
    pub fn show(&self, index: u32, shows: u64) {
        if let Some(s) = self.shown.get(index as usize) {
            s.store(shows, Ordering::Relaxed);
        }
    }

    /// A slot whose record is unchanged was looked at again (asked for, or in
    /// a dirty tile): its texture is still wanted. Whether the slot was
    /// nulled by eviction (then it is made again).
    pub fn seen_again(&self, w: &impl HostWrite, index: u32) -> bool {
        if self.keeping.contains(index) {
            w.touch(index);
        }
        self.evicted.contains(index)
    }

    /// The records of `bytes` (`step` bytes each, the first is slot `first`)
    /// whose key differs from the one their slot was made from, or whose slot
    /// was nulled by eviction: (slot, the key read) pushed to `changed`. Slots
    /// in `asked` (sorted) are left out. A record whose key is unchanged is
    /// seen again: its texture is still wanted ([`Book::seen_again`]). Returns how many unchanged records
    /// were seen again in a slot that keeps a texture (the touches; the review's counter).
    pub fn compare(&self, w: &impl HostWrite, bytes: &[u8], step: usize, first: u32, asked: &[u32], changed: &mut Vec<(u32, u64)>) -> u64 {
        let step = step.max(12);
        let made = self.made.get(first as usize..).unwrap_or_default();
        // No slot keeps a texture and none was nulled by eviction (texture
        // views off: always): an unchanged record is nothing to do, and the
        // two sets are not looked at per record.
        let plain = self.keeping.len() == 0 && self.evicted.len() == 0;
        let mut touches = 0u64;
        // Slots asked by API: walked beside the records, not searched for each.
        let mut next = asked.partition_point(|&a| a < first);
        // (Records past the heap's last slot have none: the zip ends there.)
        for (k, (record, made)) in bytes.chunks_exact(step).zip(made).enumerate() {
            // (`record::key_of`: the tag, then the key's two words.)
            let Some(&[t0, t1, t2, t3, w0, w1, w2, w3, w4, w5, w6, w7]) = record.first_chunk::<12>() else { continue };
            let tag = u32::from_le_bytes([t0, t1, t2, t3]);
            let words = u64::from_le_bytes([w0, w1, w2, w3, w4, w5, w6, w7]);
            let key = if tag == super::record::VIEW_TAG { words } else { 0 };
            let same = key == made.load(Ordering::Relaxed);
            if same && plain {
                continue;
            }
            let index = first + k as u32;
            while next < asked.len() && asked[next] < index {
                next += 1;
            }
            if next < asked.len() && asked[next] == index {
                continue;
            }
            if same {
                touches += u64::from(self.keeping.contains(index));
            }
            if !same || self.seen_again(w, index) {
                changed.push((index, key));
            }
        }
        touches
    }
}

/// The makes of one job, in a row: holds the lock of the stripe of the slot
/// being made (kept while the next slot is in the same stripe), counts in a
/// [`Tally`] of its own, and times one make in [`TIMED`].
pub(crate) struct Session<'a, W: HostWrite> {
    pub book: &'a Book,
    pub w: W,
    lock: usize,
    guard: Option<std::sync::MutexGuard<'a, ()>>,
    pub tally: Tally,
    makes: u32,
    started: Option<crate::clock::Instant>,
}

impl<W: HostWrite> Drop for Session<'_, W> {
    fn drop(&mut self) {
        self.tally.flush();
    }
}

impl<'a, W: HostWrite> Session<'a, W> {
    pub fn new(book: &'a Book, w: W) -> Self {
        Session { book, w, lock: usize::MAX, guard: None, tally: Tally::default(), makes: 0, started: None }
    }

    /// Begins a make of slot `index`: its stripe's lock is held from here
    /// until a slot of another stripe is begun or the session ends (never
    /// two locks at once).
    pub fn begin(&mut self, index: u32) {
        let lock = Book::stripe(index);
        if lock != self.lock {
            self.guard = None;
            self.guard = Some(self.book.locks[lock].0.lock().unwrap_or_else(|e| e.into_inner()));
            self.lock = lock;
        }
        self.started = self.makes.is_multiple_of(TIMED).then(crate::clock::Instant::now);
        self.makes = self.makes.wrapping_add(1);
    }

    /// The make begun of slot `index` from `key` is done (class `class` of
    /// [`MAKE_NS`]). Always true (the slot was made).
    pub fn done(&mut self, index: u32, key: u64, class: usize) -> bool {
        if let Some(k) = self.book.made.get(index as usize) {
            k.store(key, Ordering::Release);
        }
        if let Some(started) = self.started.take() {
            self.tally.make_ns[class] += started.elapsed().as_nanos() as u64 * u64::from(TIMED);
        }
        true
    }

    /// The part of a make that needs no plan, after [`begin`](Self::begin)
    /// and with the record's key read: an unchanged record (not made), a
    /// record with no view, a record the key cache knows. Whether the slot
    /// was made; `None`: the caller makes it by the plan path. `keyed`: the
    /// key cache may be asked for this key.
    pub fn quick(&mut self, index: u32, key: u64, force: bool, keyed: bool) -> Option<bool> {
        let book = self.book;
        if !force && key == book.made_key(index) {
            // Asked for again with the same record. A slot showing a texture
            // tells the texture it is still wanted (what keeps it from the
            // budget policy); one nulled by eviction is made again.
            if !crate::texture::policy::needs_make(true, false, book.seen_again(&self.w, index)) {
                return Some(false);
            }
        }
        // No view in the record (data, zeros): the null view, never the plan
        // path, the key cache or a hash.
        if key == 0 {
            self.tally.kinds[0] += 1;
            self.tally.none[NONE_KEY0] += 1;
            self.write_null(index, if book.sampler { NullKind::Sampler } else { NullKind::VIEW }, 0);
            self.settle(index, false, false, false);
            return Some(self.done(index, key, 0));
        }
        // A record seen before: one look-up, and one copy (a view, made once
        // in the cache: the slot then shows a mirror view or a sampler, keeps
        // no object, and is neither unmirrored nor a texture) or its null.
        // shortcut: a key found here (or known unmirrored, in the plan path)
        // is not looked up in the view table again: a view whose resource
        // was released since keeps its cached result in slots copied later,
        // until a region leaves or something becomes locatable (ledger).
        if !keyed {
            return None;
        }
        let table = book.table.as_ref()?;
        let w = &self.w;
        let regions = book.regions.load(Ordering::Acquire);
        let copy = |cached: Cached, stride: u32| {
            match cached {
                Cached::View(slot) => {
                    // "Unknown" **before** the host write, not after the
                    // look-up: a memo copy whose after-check fails
                    // (`KeyTable::peek`) has written the slot, and the shard
                    // may then know nothing of the key (handed out afresh),
                    // so the plan path makes the slot. A null it ends in is
                    // then always written, whatever null the slot showed
                    // before. (A plain store under the stripe's lock: no
                    // locked instruction.)
                    book.show(index, round::UNKNOWN);
                    w.copy(index, slot);
                    (cached, stride, true)
                }
                // A made texture view (found under the shard's lock, never
                // in the memo): shown only while its texture is still 2.5's.
                Cached::Shown(slot, mark) => {
                    book.show(index, round::UNKNOWN);
                    (cached, stride, w.show_texture(index, slot, key, mark))
                }
                _ => (cached, stride, true),
            }
        };
        // The memo first: no lock, and no locked instruction between this
        // slot's streaming stores and the last one's (`KeyTable::peek`). What
        // it is not sure of, the shard answers under its lock, and the copy
        // is made again there; if the shard does not know the key any more,
        // the plan path writes the slot (it shows "unknown" by then).
        let (cached, stride, shown) = table.peek(key, book.sampler, regions, copy).or_else(|| table.find(key, book.sampler, regions, copy))?;
        Some(match cached {
            Cached::Shown(_, mark) if !shown => {
                // Its texture was let go, or let go and made again, or the
                // record's resource was released: the entry goes, and the
                // plan path makes the slot (the view of the texture 2.5 gives
                // now, put afresh; a released record's null). Nothing was
                // written.
                self.tally.stats[TEXTURE_VIEW_STALE] += 1;
                table.forget_texture(key, regions, mark.serial);
                return None;
            }
            Cached::Shown(..) => {
                self.tally.stats[TEXTURE_VIEW_HITS] += 1;
                self.w.stride(index, stride);
                self.shows_texture(index);
                self.done(index, key, TEXTURE_HIT)
            }
            Cached::View(_) => {
                self.tally.stats[VIEW_HITS] += 1;
                if !book.sampler {
                    self.w.stride(index, stride);
                }
                // A view: no typed null (the slot shows "unknown" since
                // before its copy, above). (In a view heap, of a mirror place:
                // the cache keeps constant buffer and buffer views only.)
                self.settle(index, false, false, !book.sampler);
                self.done(index, key, HIT)
            }
            Cached::Null(kind) => {
                self.tally.stats[NULL_HITS] += 1;
                self.write_null(index, kind, stride);
                self.settle(index, false, false, false);
                self.done(index, key, NULL_HIT)
            }
            Cached::Texture(kind) => {
                self.tally.stats[TEXTURE_HITS] += 1;
                self.write_null(index, kind, stride);
                self.settle(index, false, true, false);
                self.done(index, key, NULL_HIT)
            }
        })
    }

    /// The sets of a slot that now shows a texture view (its texture kept by
    /// the host write): not unmirrored, not wanting a texture, not evicted,
    /// not a mirror view.
    pub fn shows_texture(&mut self, index: u32) {
        let book = self.book;
        book.set_mirror(index, false);
        book.unmirrored.remove(index);
        book.textures.remove(index);
        book.evicted.remove(index);
    }

    /// The plan path of a texture view with texture views on, after
    /// [`begin`](Self::begin), with its host texture resolved (`got`).
    /// A ready texture's view is made **once per (record key, texture
    /// serial)** in the key cache (`write(Some(cache slot), t)`) and copied
    /// to the slot; a key already holding this texture's view is one copy.
    /// Without a key cache (or `keyed` false, or no slot) it is made in
    /// place (`write(None, t)`). `write` says whether a view was made (an
    /// unordered view of a depth texture with no twin is not); a waiting or
    /// missing texture, or a view not made, is the null `null` (stride
    /// `stride`) and **never cached**. The caller notes the slot's sets and
    /// keep from what this returns.
    pub fn texture_view<T>(
        &mut self,
        index: u32,
        key: u64,
        keyed: bool,
        stride: u32,
        shape: (bool, u32),
        null: NullKind,
        got: Resolved<T>,
        mut write: impl FnMut(Option<u32>, &T) -> bool,
    ) -> TextureMade<T> {
        let book = self.book;
        let (t, serial) = match got {
            Resolved::Ready(t, serial) => (t, serial),
            Resolved::Waiting(serial) => {
                self.write_null(index, null, stride);
                return TextureMade::Waiting(serial);
            }
            Resolved::No => {
                self.write_null(index, null, stride);
                return TextureMade::Null;
            }
        };
        let mark = TextureMark { serial, unordered: shape.0, dimension: shape.1 };
        if keyed && let Some(table) = book.table.as_ref() {
            let w = &self.w;
            let regions = book.regions.load(Ordering::Acquire);
            let put = table.put_texture(key, regions, stride, mark, |slot, fresh| {
                let made = !fresh || write(Some(slot), &t);
                if made {
                    book.show(index, round::UNKNOWN);
                    w.copy(index, slot);
                }
                (made, (made, fresh))
            });
            if let Some((made, fresh)) = put {
                if !made {
                    self.write_null(index, null, stride);
                    return TextureMade::Null;
                }
                self.tally.stats[if fresh { TEXTURE_VIEW_PUTS } else { TEXTURE_VIEW_HITS }] += 1;
                return TextureMade::Shown(t);
            }
        }
        book.show(index, round::UNKNOWN);
        if write(None, &t) {
            TextureMade::Shown(t)
        } else {
            self.write_null(index, null, stride);
            TextureMade::Null
        }
    }

    /// The sets of a slot that now keeps no texture and waits for no upload:
    /// whether its memory is not in the mirror, and whether it is a texture
    /// not shown (made again at `retexture`); `mirror`: whether it now shows
    /// a view made of a mirror place. (Each set is changed by its own atomic
    /// and / or, and only when the slot's bit is not as wanted.)
    pub fn settle(&mut self, index: u32, unmirrored: bool, texture: bool, mirror: bool) {
        let book = self.book;
        book.set_mirror(index, mirror);
        if unmirrored {
            book.unmirrored.put(index);
        } else {
            book.unmirrored.remove(index);
        }
        if texture {
            book.textures.put(index);
        } else {
            book.textures.remove(index);
        }
        book.evicted.remove(index);
        if book.keeping.contains(index) {
            self.w.unkeep(index);
        }
    }

    /// Makes slot `index` the null `kind` with strides word `stride`, from
    /// the typed null block. **No write** when the slot is known to show
    /// exactly that null and strides word already (counted); a slot whose
    /// state is unknown is always written. Under the slot's stripe lock.
    pub fn write_null(&mut self, index: u32, kind: NullKind, stride: u32) {
        let Some(shows) = self.book.shown.get(index as usize) else { return };
        let Some(new) = round::null_write(shows.load(Ordering::Relaxed), kind, stride) else {
            self.tally.none[NULL_ALREADY] += 1;
            return;
        };
        self.w.null(index, kind);
        if !self.book.sampler {
            self.w.stride(index, stride);
        }
        shows.store(new, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// A host heap as plain memory: 32-byte slots written as vkd3d-proton
    /// writes them (two streaming 16-byte stores a descriptor), a key
    /// cache heap, a null block and a strides table.
    pub(crate) struct Plain {
        host: Box<[std::cell::UnsafeCell<Slot>]>,
        cache: Box<[Slot]>,
        strides: Box<[AtomicU32]>,
        /// Plain stores in place of the streaming ones (the benchmark's
        /// second pass: the bookkeeping alone).
        pub plain: bool,
        pub touched: AtomicU64,
        pub unkept: AtomicU64,
    }

    #[repr(C, align(32))]
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) struct Slot(pub [u64; 4]);

    // SAFETY: each host slot is written by the one thread that makes it (the
    // slot's lock); the tests read them after the writers are joined.
    unsafe impl Sync for Plain {}

    /// What a host slot holds after the null `kind` was written.
    pub(crate) fn null_slot(kind: NullKind) -> Slot {
        Slot([u64::MAX, u64::from(kind.code()), 0, 0])
    }

    /// What slot `slot` of the key cache's heap holds.
    pub(crate) fn cache_slot(slot: u32) -> Slot {
        Slot([u64::from(slot) + 1, 7, u64::from(slot) << 8, 9])
    }

    impl Plain {
        pub(crate) fn new(count: u32, cache: u32) -> Plain {
            Plain {
                host: (0..count).map(|_| std::cell::UnsafeCell::new(Slot([0; 4]))).collect(),
                cache: (0..cache).map(cache_slot).collect(),
                strides: (0..count).map(|_| AtomicU32::new(0)).collect(),
                plain: false,
                touched: AtomicU64::new(0),
                unkept: AtomicU64::new(0),
            }
        }

        /// Every host slot holds `slot` (as a host heap filled with a null).
        pub(crate) fn fill(&self, slot: Slot) {
            for s in self.host.iter() {
                // SAFETY: see `Sync` (before any writer starts).
                unsafe { *s.get() = slot };
            }
        }

        pub(crate) fn slot(&self, index: u32) -> Slot {
            // SAFETY: see `Sync`.
            unsafe { *self.host[index as usize].get() }
        }

        pub(crate) fn stride_of(&self, index: u32) -> u32 {
            self.strides[index as usize].load(Ordering::Relaxed)
        }

        fn store(&self, to: u32, from: &Slot) {
            let to = self.host[to as usize].get();
            if self.plain {
                // SAFETY: an aligned slot of ours.
                unsafe { *to = *from };
                return;
            }
            #[cfg(target_arch = "x86_64")]
            // SAFETY: an aligned slot of ours, two aligned 16-byte streaming stores.
            unsafe {
                use core::arch::x86_64::{__m128i, _mm_load_si128, _mm_stream_si128};
                let from = std::ptr::from_ref(from).cast::<__m128i>();
                _mm_stream_si128(to.cast::<__m128i>(), _mm_load_si128(from));
                _mm_stream_si128(to.cast::<__m128i>().add(1), _mm_load_si128(from.add(1)));
            }
            #[cfg(not(target_arch = "x86_64"))]
            // SAFETY: an aligned slot of ours.
            unsafe {
                *to = *from
            };
        }
    }

    impl HostWrite for Plain {
        fn copy(&self, to: u32, from: u32) {
            self.store(to, &self.cache[from as usize]);
        }
        fn null(&self, to: u32, kind: NullKind) {
            self.store(to, &null_slot(kind));
        }
        fn stride(&self, to: u32, word: u32) {
            self.strides[to as usize].store(word, Ordering::Relaxed);
        }
        fn touch(&self, _: u32) {
            self.touched.fetch_add(1, Ordering::Relaxed);
        }
        fn unkeep(&self, _: u32) {
            self.unkept.fetch_add(1, Ordering::Relaxed);
        }
        fn show_texture(&self, _: u32, _: u32, _: u64, _: TextureMark) -> bool {
            // (No textures here: `Textured` is the texture test bed.)
            false
        }
    }

    /// Ends a thread's streaming stores (as `sync::flush_stores`).
    pub(crate) fn fence() {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: a store fence.
        unsafe {
            core::arch::x86_64::_mm_sfence()
        };
    }

    /// A view record's key (never 0).
    pub(crate) fn view_key(i: u32) -> u64 {
        1 << 32 | u64::from(i)
    }

    /// A texture record's key.
    pub(crate) fn texture_key(i: u32) -> u64 {
        2 << 32 | u64::from(i)
    }

    /// A book with `views` view keys and `textures` texture-null keys
    /// (alternating two dimensions) in its key cache.
    pub(crate) fn warm(count: u32, views: u32, textures: u32) -> Book {
        // (An epoch of the test's own: other tests move the real one.)
        static QUIET: AtomicU64 = AtomicU64::new(0);
        let mut book = Book::new(count, false, 1 << 18);
        book.regions = &QUIET;
        let table = book.table.as_ref().unwrap();
        for i in 0..views {
            assert!(table.put_view(view_key(i), false, 0, i % 5 * 4, |_, fresh| (true, fresh)).unwrap());
        }
        for i in 0..textures {
            table.put_null(texture_key(i), false, 0, Cached::Texture(NullKind::TextureSrv(if i % 2 == 0 { 4 } else { 9 })), 0);
        }
        book
    }

    /// One make as `HostHeap::make_key` does it (the plan path left out:
    /// every key here is known).
    pub(crate) fn make_key<W: HostWrite>(s: &mut Session<'_, W>, index: u32, key: u64) -> bool {
        s.begin(index);
        s.quick(index, key, false, true).expect("a key the cache knows")
    }

    #[test]
    fn the_quick_part_of_a_make() {
        let book = warm(4096, 100, 10);
        let w = Plain::new(4096, 1 << 18);
        book.show_all(round::shown(NullKind::VIEW, 0));
        let s = &mut Session::new(&book, &w);
        // An unchanged record is not made; data over a null slot is not written.
        assert!(!make_key(s, 5, 0));
        assert_eq!(w.slot(5), Slot([0; 4]));
        // A cached view: its descriptor and strides word, and the slot shows "unknown".
        assert!(make_key(s, 5, view_key(7)));
        fence();
        let slot = book.table.as_ref().unwrap().find(view_key(7), false, 0, |c, _| c).unwrap();
        let Cached::View(slot) = slot else { panic!("{slot:?}") };
        assert_eq!((w.slot(5), w.stride_of(5), book.made_key(5)), (cache_slot(slot), 7 % 5 * 4, view_key(7)));
        assert!(!make_key(s, 5, view_key(7)), "the same record again");
        // Data over a view: the null view is written, and its strides word.
        assert!(make_key(s, 5, 0));
        fence();
        assert_eq!((w.slot(5), w.stride_of(5), book.made_key(5)), (null_slot(NullKind::VIEW), 0, 0));
        // A texture null (views off): written by its dimension, kept among the textures.
        assert!(make_key(s, 5, texture_key(1)));
        fence();
        assert_eq!(w.slot(5), null_slot(NullKind::TextureSrv(9)));
        assert!(book.textures.contains(5));
        // Another texture of that dimension: made (its key), not written.
        assert_eq!(s.tally.none[NULL_ALREADY], 0);
        assert!(make_key(s, 5, texture_key(3)));
        assert_eq!(s.tally.none[NULL_ALREADY], 1);
        assert_eq!(book.made_key(5), texture_key(3));
        // The judges' case: a cached view, a null of another kind written
        // by the plan path (an unmirrored record), the same view again: the
        // view is written again (a view shows "unknown", so does the slot
        // after it; the null is not skipped either).
        assert!(make_key(s, 7, view_key(8)));
        s.begin(7);
        s.write_null(7, NullKind::BufferSrv, 4);
        s.settle(7, true, false, false);
        s.done(7, view_key(5000), 3);
        fence();
        assert_eq!((w.slot(7), w.stride_of(7)), (null_slot(NullKind::BufferSrv), 4));
        assert!(book.unmirrored.contains(7));
        assert!(make_key(s, 7, view_key(8)));
        fence();
        assert_ne!(w.slot(7), null_slot(NullKind::BufferSrv));
        assert!(!book.unmirrored.contains(7));
        // A key the cache does not know is the plan path's.
        s.begin(6);
        assert_eq!(s.quick(6, view_key(5000), false, true), None);
        assert_eq!(s.quick(6, view_key(7), false, false), None, "not keyed");
        // A slot nulled by eviction is made again from the same record.
        make_key(s, 9, view_key(1));
        book.evicted.put(9);
        assert!(make_key(s, 9, view_key(1)));
        assert!(!book.evicted.contains(9));
        // A slot that kept a texture lets it go when it is made as anything else.
        book.keeping.put(11);
        assert!(make_key(s, 11, view_key(2)));
        assert_eq!(w.unkept.load(Ordering::Relaxed), 1);
        // The counts are the session's own until it ends.
        let hits = s.tally.stats[VIEW_HITS];
        assert!(hits >= 5 && s.tally.kinds[0] == 1 && s.tally.none[NONE_KEY0] == 1, "{hits}");
    }

    /// Review 1 (host.rs, a stale mirror place): a slot that shows a mirror
    /// view is made again once a region left the directory, though its
    /// record's key is the same; slots that show nulls are not, and it is
    /// asked for once a move.
    #[test]
    fn slots_showing_mirror_views_are_made_again_when_a_region_left() {
        let regions: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
        let mut book = warm(4096, 100, 10);
        book.regions = regions;
        book.regions_seen.store(0, Ordering::Relaxed);
        let w = Plain::new(4096, 1 << 18);
        let s = &mut Session::new(&book, &w);
        assert!(make_key(s, 5, view_key(7)));
        assert!(make_key(s, 6, view_key(8)));
        assert!(make_key(s, 9, texture_key(1)), "a texture null: no mirror view");
        assert!(make_key(s, 6, 0), "data over the view at 6: a null now");
        assert!(book.stale_mirror().is_empty(), "no region left");
        // The same record again: not made (the shortcut this fix goes around).
        assert!(!make_key(s, 5, view_key(7)));
        regions.fetch_add(2, Ordering::Relaxed);
        assert_eq!(book.stale_mirror(), vec![5], "only the slot that shows a mirror view");
        assert!(book.stale_mirror().is_empty(), "once a move");
        // Made with `force`, as the sync does: made though the key is the same.
        s.begin(5);
        assert_eq!(s.quick(5, view_key(7), true, true), None, "the cache dropped its views with the epoch: the plan path makes it anew");
        // (The plan path's own end, as `HostHeap::make_locked`: a null of the
        // view's kind where the address is not in the mirror any more.)
        s.write_null(5, NullKind::BufferSrv, 0);
        s.settle(5, true, false, false);
        s.done(5, view_key(7), 3);
        regions.fetch_add(2, Ordering::Relaxed);
        assert!(book.stale_mirror().is_empty(), "it shows no mirror view any more");
    }

    /// A host that hands the key cache's shard of `key` out afresh in the
    /// middle of a descriptor copy (as another helper does, whose look-up
    /// in that shard came with a later regions epoch): the memo copy that
    /// called it fails its after-check.
    struct Moving<'a> {
        plain: &'a Plain,
        table: &'a KeyTable,
        key: u64,
        copies: AtomicU32,
    }

    impl HostWrite for Moving<'_> {
        fn copy(&self, to: u32, from: u32) {
            self.plain.copy(to, from);
            self.copies.fetch_add(1, Ordering::Relaxed);
            // (Not kept: the shard only moves on, its views dropped.)
            assert_eq!(self.table.put_view(self.key, false, 1, 0, |_, fresh| (false, fresh)), Some(true));
        }
        fn null(&self, to: u32, kind: NullKind) {
            self.plain.null(to, kind);
        }
        fn stride(&self, to: u32, word: u32) {
            self.plain.stride(to, word);
        }
        fn touch(&self, index: u32) {
            self.plain.touch(index);
        }
        fn unkeep(&self, index: u32) {
            self.plain.unkeep(index);
        }
        fn show_texture(&self, to: u32, from: u32, key: u64, mark: TextureMark) -> bool {
            self.plain.show_texture(to, from, key, mark)
        }
    }

    /// Review 2 (book.rs, the memo copy): a lock-free memo copy that fails
    /// its after-check has written the host slot, and the shard may know
    /// nothing of the key any more. The slot then shows "unknown", so the
    /// null the plan path ends in is written, though it is exactly the null
    /// the slot showed before the copy.
    #[test]
    fn a_memo_copy_that_fails_its_after_check_leaves_the_slot_unknown() {
        let book = warm(4096, 100, 0);
        let plain = Plain::new(4096, 1 << 18);
        let table = book.table.as_ref().unwrap();
        // Slot 5 shows the null of an unmirrored buffer record (the plan path's end).
        {
            let s = &mut Session::new(&book, &plain);
            s.begin(5);
            s.write_null(5, NullKind::BufferSrv, 4);
            s.settle(5, true, false, false);
            s.done(5, view_key(5000), 3);
        }
        fence();
        assert_eq!(plain.slot(5), null_slot(NullKind::BufferSrv));
        assert_eq!(book.shown[5].load(Ordering::Relaxed), round::shown(NullKind::BufferSrv, 4));
        // The title copies a record in whose view the memo holds; the shard
        // is handed out afresh during the copy.
        let Cached::View(cached) = table.find(view_key(7), false, 0, |c, _| c).unwrap() else { panic!() };
        let w = Moving { plain: &plain, table, key: view_key(7), copies: AtomicU32::new(0) };
        let s = &mut Session::new(&book, w);
        s.begin(5);
        assert_eq!(s.quick(5, view_key(7), false, true), None, "neither the memo nor the shard answers: the plan path's");
        fence();
        assert_eq!(s.w.copies.load(Ordering::Relaxed), 1, "the memo's copy ran, and only it");
        assert_eq!(plain.slot(5), cache_slot(cached), "the host slot was written");
        assert_eq!(book.shown[5].load(Ordering::Relaxed), round::UNKNOWN, "so it does not show the null any more");
        // The plan path finds the record unmirrored (its region left): the
        // same null as before the copy. It is written.
        s.write_null(5, NullKind::BufferSrv, 4);
        s.settle(5, true, false, false);
        s.done(5, view_key(7), 3);
        fence();
        assert_eq!(s.tally.none[NULL_ALREADY], 0, "not left out as shown already");
        assert_eq!((plain.slot(5), plain.stride_of(5)), (null_slot(NullKind::BufferSrv), 4));
        assert_eq!(book.shown[5].load(Ordering::Relaxed), round::shown(NullKind::BufferSrv, 4));
    }

    /// A session holds one stripe's lock at a time, and lets it go at its end.
    #[test]
    fn a_session_holds_the_lock_of_the_stripe_it_makes_in() {
        let book = warm(1 << 14, 10, 0);
        let w = Plain::new(1 << 14, 1 << 18);
        let free = |index: u32| book.locks[Book::stripe(index)].0.try_lock().is_ok();
        {
            let s = &mut Session::new(&book, &w);
            make_key(s, 3, view_key(1));
            assert!(!free(3) && !free(1023), "the stripe of slots 0..1024 is held");
            assert!(free(1024));
            make_key(s, 1000, view_key(2));
            assert!(!free(3));
            make_key(s, 5000, view_key(3));
            assert!(free(3) && !free(5000), "one lock at a time");
        }
        assert!(free(5000));
        // Sessions making in one stripe at once: every slot is made whole
        // (each waits for the other's row).
        std::thread::scope(|scope| {
            for t in 0..4u32 {
                let (book, w) = (&book, &w);
                scope.spawn(move || {
                    for round in 0..50u32 {
                        let s = &mut Session::new(book, w);
                        for index in 2048..2048 + 512 {
                            make_key(s, index, if (round + t) % 2 == 0 { 0 } else { view_key((index + t) % 10) });
                        }
                        fence();
                    }
                });
            }
        });
        for index in 2048..2048 + 512 {
            let key = book.made_key(index);
            let want = if key == 0 {
                null_slot(NullKind::VIEW)
            } else {
                let Cached::View(slot) = book.table.as_ref().unwrap().find(key, false, 0, |c, _| c).unwrap() else { panic!() };
                cache_slot(slot)
            };
            assert_eq!(w.slot(index), want, "slot {index} holds what it was last made from");
        }
    }

    #[test]
    fn the_compare_finds_changed_records_only() {
        let book = warm(4096, 100, 0);
        let w = Plain::new(4096, 1 << 18);
        let mut bytes = vec![0u8; 32 * 64];
        let put = |bytes: &mut [u8], k: usize, key: u64| {
            bytes[32 * k..32 * k + 4].copy_from_slice(&super::super::record::VIEW_TAG.to_le_bytes());
            bytes[32 * k + 4..32 * k + 12].copy_from_slice(&key.to_le_bytes());
        };
        put(&mut bytes, 3, view_key(3));
        put(&mut bytes, 4, view_key(4));
        put(&mut bytes, 10, view_key(10));
        // (A record that is not a view's, whatever its other words: key 0.)
        bytes[32 * 20 + 4..32 * 20 + 12].copy_from_slice(&view_key(20).to_le_bytes());
        let mut changed = Vec::new();
        book.compare(&w, &bytes, 32, 100, &[7, 104, 4000], &mut changed);
        assert_eq!(changed, vec![(103, view_key(3)), (110, view_key(10))], "slot 104 was asked by API: left out");
        let s = &mut Session::new(&book, &w);
        for &(index, key) in &changed {
            make_key(s, index, key);
        }
        changed.clear();
        book.evicted.put(120);
        book.keeping.put(121);
        book.compare(&w, &bytes, 32, 100, &[120], &mut changed);
        assert_eq!(changed, vec![(104, view_key(4))], "the unchanged are not made; the asked one is left out");
        changed.clear();
        book.compare(&w, &bytes, 32, 100, &[], &mut changed);
        assert_eq!(changed, vec![(104, view_key(4)), (120, 0)], "an evicted slot is made again");
        assert_eq!(w.touched.load(Ordering::Relaxed), 2, "a slot keeping a texture was seen again, twice");
        // Sampler records step 16; records past the heap's end have no slot.
        changed.clear();
        book.compare(&w, &bytes[..16 * 8], 16, 4090, &[], &mut changed);
        assert!(changed.is_empty(), "{changed:?}");
        let mut samplers = vec![0u8; 16 * 8];
        samplers[16 * 5..16 * 5 + 4].copy_from_slice(&super::super::record::VIEW_TAG.to_le_bytes());
        samplers[16 * 5 + 4..16 * 5 + 12].copy_from_slice(&view_key(1).to_le_bytes());
        samplers[16 * 7..16 * 7 + 4].copy_from_slice(&super::super::record::VIEW_TAG.to_le_bytes());
        book.compare(&w, &samplers, 16, 4090, &[], &mut changed);
        assert_eq!(changed, vec![(4095, view_key(1))], "record 5 is slot 4095, the last; 6 and 7 have none");
    }

    /// What the benchmark measures, per thread: slots of its own part of the
    /// heap, in grains as the sync's compare jobs take them.
    struct Shape {
        threads: usize,
        /// Slots a thread makes a round.
        slots: u32,
        /// One slot made of this many (the title: ~100k of ~300k looked at).
        every: u32,
    }

    /// Thread nanoseconds a make over the rounds `timed` says: `rounds`
    /// rounds of `key_of(round, slot)` over every thread's slots.
    fn time_makes(book: &Book, w: &Plain, shape: &Shape, rounds: u32, timed: impl Fn(u32) -> bool + Sync, key_of: impl Fn(u32, u32) -> u64 + Sync) -> f64 {
        let total = AtomicU64::new(0);
        let made = AtomicU64::new(0);
        std::thread::scope(|s| {
            for t in 0..shape.threads as u32 {
                let (total, made, key_of, timed) = (&total, &made, &key_of, &timed);
                s.spawn(move || {
                    let first = t * shape.slots * shape.every;
                    let (mut ns, mut n) = (0, 0);
                    for round in 0..rounds {
                        let started = std::time::Instant::now();
                        let mut k = 0;
                        // (A session a grain of 2,048 records, as a compare job.)
                        for grain in (0..shape.slots).step_by((2048 / shape.every) as usize) {
                            let s = &mut Session::new(book, w);
                            for slot in grain..(grain + 2048 / shape.every).min(shape.slots) {
                                let index = first + slot * shape.every;
                                k += u64::from(make_key(s, index, key_of(round, index)));
                            }
                            fence();
                        }
                        assert_eq!(k, u64::from(shape.slots), "every make was a make");
                        if timed(round) {
                            ns += started.elapsed().as_nanos() as u64;
                            n += k;
                        }
                    }
                    total.fetch_add(ns, Ordering::Relaxed);
                    made.fetch_add(n, Ordering::Relaxed);
                });
            }
        });
        total.into_inner() as f64 / made.into_inner() as f64
    }

    /// The per-slot bookkeeping, natively, with the device call a streaming
    /// store as vkd3d-proton's (and then a plain store: the bookkeeping
    /// alone): thread ns per cache hit, per texture null, per record with no
    /// view (written, and already shown), per compared record. On 1 thread
    /// and on 8 (the pool: the caller and 7 helpers).
    #[test]
    #[ignore = "synthetic release benchmark; run with --release --ignored --nocapture"]
    fn benchmark_slot_bookkeeping() {
        const VIEWS: u32 = 40_000;
        const TEXTURES: u32 = 2_000;
        const SLOTS: u32 = 12_500;
        const EVERY: u32 = 3;
        const ROUNDS: u32 = 40;
        crate::clock::start();
        std::thread::sleep(std::time::Duration::from_millis(600));
        let _ = crate::clock::Instant::now();
        let mix = |a: u32, b: u32| (u64::from(a) << 32 | u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 33;
        for (threads, plain) in [(1usize, false), (8, false), (1, true), (8, true)] {
            let shape = Shape { threads, slots: SLOTS, every: EVERY };
            let count = threads as u32 * SLOTS * EVERY;
            let book = warm(count, VIEWS, TEXTURES);
            let mut w = Plain::new(count, 1 << 18);
            w.plain = plain;
            let w = &w;
            let view = |round: u32, index: u32| view_key((mix(round, index) % u64::from(VIEWS)) as u32);
            // A cache hit: a view key seen before, another one each round.
            let hit = time_makes(&book, w, &shape, ROUNDS, |_| true, view);
            // A texture null, of another dimension each round (written each time).
            let texture = time_makes(&book, w, &shape, ROUNDS, |_| true, |round, index| texture_key((mix(round, index) % u64::from(TEXTURES / 2)) as u32 * 2 + (round & 1)));
            // The same dimension as shown, another key: made, not written.
            let already = time_makes(&book, w, &shape, ROUNDS, |_| true, |round, index| texture_key(((mix(0, index) + u64::from(round)) % u64::from(TEXTURES / 2)) as u32 * 2 + 1));
            // No view over a view (written): the even rounds; a view again in the odd ones.
            let key0 = time_makes(&book, w, &shape, ROUNDS, |round| round & 1 == 0, |round, index| if round & 1 == 0 { 0 } else { view(round, index) });
            // The compare: every record of the threads' parts, none changed, 4 passes.
            let records = (SLOTS * EVERY) as usize;
            let total = AtomicU64::new(0);
            std::thread::scope(|s| {
                for t in 0..threads as u32 {
                    let (book, total) = (&book, &total);
                    s.spawn(move || {
                        let first = t * SLOTS * EVERY;
                        let mut bytes = vec![0u8; records * 32];
                        for k in 0..records {
                            let key = book.made_key(first + k as u32);
                            if key != 0 {
                                bytes[32 * k..32 * k + 4].copy_from_slice(&super::super::record::VIEW_TAG.to_le_bytes());
                                bytes[32 * k + 4..32 * k + 12].copy_from_slice(&key.to_le_bytes());
                            }
                        }
                        let mut scratch = vec![0u8; 2048 * 32];
                        let mut changed = Vec::new();
                        let started = std::time::Instant::now();
                        for _ in 0..4 {
                            // (Grains of 2,048 records, each copied once and compared, as the sync reads them.)
                            for (g, grain) in bytes.chunks(2048 * 32).enumerate() {
                                scratch[..grain.len()].copy_from_slice(grain);
                                book.compare(w, std::hint::black_box(&scratch[..grain.len()]), 32, first + g as u32 * 2048, &[], &mut changed);
                            }
                        }
                        total.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        assert!(changed.is_empty(), "{}", changed.len());
                    });
                }
            });
            let compare = total.into_inner() as f64 / (4 * records * threads) as f64;
            println!(
                "{threads} thread(s), {} stores: thread ns a make: cache hit {hit:6.1}, texture null written {texture:6.1}, null already shown {already:6.1}, \
                 no view written {key0:6.1}; ns a compared record {compare:5.2}",
                if plain { "plain    " } else { "streaming" }
            );
        }
    }

    /// The texture test bed: host slots and a key cache heap that texture
    /// views are written into (`write`: the record's key and the texture's
    /// serial), and 2.5's registry as one current serial per texture
    /// (`serial >> 16` names the texture; a serial is alive while it is its
    /// texture's current one: one let go has none, one made again a later).
    pub(crate) struct Textured {
        host: Box<[std::cell::UnsafeCell<Slot>]>,
        cache: Box<[std::cell::UnsafeCell<Slot>]>,
        pub current: Box<[AtomicU32]>,
        /// Host slot -> the serial it keeps (`HostHeap::keep`).
        pub kept: Mutex<std::collections::HashMap<u32, u32>>,
        /// Record keys whose resource was released (`record::gone_for_good`).
        pub gone: Mutex<std::collections::HashSet<u64>>,
    }

    /// [`Textured::current`]: the generation of a texture's serial, and the
    /// bit that says its last one was let go (never in a serial handed out).
    const GEN: u32 = 0x7fff;
    const GONE: u32 = 0x8000;

    // SAFETY: a host slot is written by the one thread that makes it (its
    // stripe's lock, or its own slots in the stress); a cache slot is written
    // and copied from under its key shard's lock.
    unsafe impl Sync for Textured {}

    /// What a texture view of record `key` on texture serial `serial` is.
    pub(crate) fn texture_slot(key: u64, serial: u32) -> Slot {
        Slot([key, u64::from(serial), 0xAB, 0])
    }

    impl Textured {
        pub(crate) fn new(count: u32, cache: u32, textures: u32) -> Textured {
            Textured {
                host: (0..count).map(|_| std::cell::UnsafeCell::new(Slot([0; 4]))).collect(),
                cache: (0..cache).map(|_| std::cell::UnsafeCell::new(Slot([0; 4]))).collect(),
                current: (0..textures).map(|_| AtomicU32::new(0)).collect(),
                kept: Mutex::new(Default::default()),
                gone: Mutex::new(Default::default()),
            }
        }

        pub(crate) fn slot(&self, index: u32) -> Slot {
            // SAFETY: see `Sync`.
            unsafe { *self.host[index as usize].get() }
        }

        pub(crate) fn alive(&self, serial: u32) -> bool {
            self.current[(serial >> 16) as usize].load(Ordering::SeqCst) == serial
        }

        /// Texture `id` made (again): its new serial (one writer at a time).
        pub(crate) fn remake(&self, id: u32) -> u32 {
            let c = &self.current[id as usize];
            let serial = id << 16 | ((c.load(Ordering::SeqCst) & GEN) + 1);
            c.store(serial, Ordering::SeqCst);
            serial
        }

        /// Texture `id` let go: no serial of it is alive (one writer at a time).
        pub(crate) fn let_go(&self, id: u32) {
            let c = &self.current[id as usize];
            c.store(id << 16 | (c.load(Ordering::SeqCst) & GEN) | GONE, Ordering::SeqCst);
        }

        /// `texture::write`: the view of `key` on `serial`, into slot `slot`
        /// of the cache heap or (none) host slot `index`.
        pub(crate) fn write(&self, slot: Option<u32>, index: u32, key: u64, serial: u32) {
            let to = match slot {
                Some(slot) => self.cache[slot as usize].get(),
                None => self.host[index as usize].get(),
            };
            // SAFETY: see `Sync`.
            unsafe { *to = texture_slot(key, serial) };
        }

        pub(crate) fn kept(&self, index: u32) -> Option<u32> {
            self.kept.lock().unwrap().get(&index).copied()
        }
    }

    impl HostWrite for Textured {
        fn copy(&self, to: u32, from: u32) {
            // SAFETY: see `Sync`.
            unsafe { *self.host[to as usize].get() = *self.cache[from as usize].get() };
        }
        fn null(&self, to: u32, kind: NullKind) {
            // SAFETY: see `Sync`.
            unsafe { *self.host[to as usize].get() = null_slot(kind) };
        }
        fn stride(&self, _: u32, _: u32) {}
        fn touch(&self, _: u32) {}
        fn unkeep(&self, index: u32) {
            self.kept.lock().unwrap().remove(&index);
        }
        fn show_texture(&self, to: u32, from: u32, key: u64, mark: TextureMark) -> bool {
            if self.gone.lock().unwrap().contains(&key) || !self.alive(mark.serial) {
                return false;
            }
            self.copy(to, from);
            self.kept.lock().unwrap().insert(to, mark.serial);
            true
        }
    }

    /// A make of a texture record as `Maker::make_locked` does it: the quick
    /// part, else the plan path with the texture resolved now (`got`: the
    /// texture's current serial, or waiting), noting what the slot keeps.
    pub(crate) fn make_texture(s: &mut Session<'_, &Textured>, index: u32, key: u64, got: impl FnOnce() -> Resolved<u32>) -> TextureMade<u32> {
        s.begin(index);
        if let Some(made) = s.quick(index, key, false, true) {
            assert!(made);
            let w = s.w;
            return TextureMade::Shown(w.kept(index).expect("a hit keeps its texture"));
        }
        let w = s.w;
        let made = s.texture_view(index, key, true, 0, (false, 4), NullKind::texture_srv(4), got(), |slot, &serial| {
            w.write(slot, index, key, serial);
            true
        });
        match made {
            TextureMade::Shown(serial) => {
                w.kept.lock().unwrap().insert(index, serial);
                s.shows_texture(index);
            }
            TextureMade::Waiting(_) | TextureMade::Null => {
                w.kept.lock().unwrap().remove(&index);
            }
        }
        s.done(index, key, 6);
        made
    }

    fn shown(made: &TextureMade<u32>) -> Option<u32> {
        match made {
            TextureMade::Shown(serial) => Some(*serial),
            _ => None,
        }
    }

    /// C1: a made texture view is made once per (record key, texture serial)
    /// and copied after that; a hit keeps its texture; a texture let go (by
    /// eviction) or made again is never shown from the cache; a waiting or
    /// missing texture, or a view not made, is never cached.
    #[test]
    fn made_texture_views_are_copied_while_their_texture_lives() {
        let book = warm(4096, 0, 0);
        let w = Textured::new(4096, 1 << 18, 8);
        let s = &mut Session::new(&book, &w);
        let key = texture_key(1);
        let first = w.remake(1);
        let ready = |serial| move || Resolved::Ready(serial, serial);
        // First sight: made into the cache, copied to the slot.
        assert_eq!(shown(&make_texture(s, 3, key, ready(first))), Some(first));
        assert_eq!(w.slot(3), texture_slot(key, first));
        assert_eq!(s.tally.stats[TEXTURE_VIEW_PUTS], 1);
        // Seen again in another slot: one copy (the plan path's resolve is never asked), kept, touched.
        let never = || -> Resolved<u32> { panic!("a hit does not resolve") };
        assert_eq!(shown(&make_texture(s, 4, key, never)), Some(first));
        assert_eq!((w.slot(4), w.kept(4), book.made_key(4)), (texture_slot(key, first), Some(first), key));
        assert_eq!(s.tally.stats[TEXTURE_VIEW_HITS], 1);
        assert!(!book.textures.contains(4) && !book.evicted.contains(4) && !book.unmirrored.contains(4));
        // Not in the memo: a hit goes through the shard (where the texture is checked).
        let table = book.table.as_ref().unwrap();
        assert_eq!(table.peek(key, false, 0, |c, _| c), None);
        // A slot nulled by eviction (its texture went: `evict_textures`) asked for again with its texture
        // let go: nothing is copied from the cache; the entry goes; the plan path makes the texture again.
        w.let_go(1);
        book.evicted.put(4);
        // SAFETY: as `evict_textures` (the slot's null).
        unsafe { *w.host[4].get() = null_slot(NullKind::texture_srv(4)) };
        s.begin(4);
        assert_eq!(s.quick(4, key, false, true), None, "the cache does not show a texture let go");
        assert_eq!(w.slot(4), null_slot(NullKind::texture_srv(4)));
        assert_eq!(s.tally.stats[TEXTURE_VIEW_STALE], 1);
        assert_eq!(table.find(key, false, 0, |c, _| c), None, "the stale entry is gone");
        let again = w.remake(1);
        assert_ne!(again, first);
        assert_eq!(shown(&make_texture(s, 4, key, ready(again))), Some(again));
        assert_eq!((w.slot(4), w.kept(4)), (texture_slot(key, again), Some(again)));
        assert!(!book.evicted.contains(4));
        assert_eq!(s.tally.stats[TEXTURE_VIEW_PUTS], 2);
        // Made again while an entry of the old texture is still there (no slot asked in between).
        let third = w.remake(1);
        s.begin(5);
        assert_eq!(s.quick(5, key, false, true), None);
        assert_eq!(shown(&make_texture(s, 5, key, ready(third))), Some(third));
        assert_eq!(w.slot(5), texture_slot(key, third));
        // ... and the plan path itself makes the view over an entry of another texture.
        let fourth = w.remake(1);
        assert_eq!(shown(&{
            s.begin(6);
            let w = s.w;
            let m = s.texture_view(6, key, true, 0, (false, 4), NullKind::texture_srv(4), Resolved::Ready(fourth, fourth), |slot, &serial| {
                w.write(slot, 6, key, serial);
                true
            });
            s.done(6, key, 6);
            m
        }), Some(fourth));
        assert_eq!(w.slot(6), texture_slot(key, fourth));
        assert!(matches!(table.find(key, false, 0, |c, _| c), Some(Cached::Shown(_, m)) if m.serial == fourth));
        // A record whose resource was released (the title copies the stale record on): its texture is
        // still alive, but the cache does not show it; the plan path makes the slot (the null).
        w.gone.lock().unwrap().insert(key);
        s.begin(11);
        assert_eq!(s.quick(11, key, false, true), None, "a released record is not shown from the cache");
        assert_eq!(table.find(key, false, 0, |c, _| c), None);
        w.gone.lock().unwrap().remove(&key);
        // Waiting for the first upload: the null, never cached (a later slot is the plan path's again).
        let waiting = texture_key(2);
        let made = make_texture(s, 7, waiting, || Resolved::Waiting(9));
        assert!(matches!(made, TextureMade::Waiting(9)));
        assert_eq!(w.slot(7), null_slot(NullKind::texture_srv(4)));
        assert_eq!(table.find(waiting, false, 0, |c, _| c), None);
        s.begin(8);
        assert_eq!(s.quick(8, waiting, false, true), None);
        // No host copy: the null, never cached.
        let missing = texture_key(3);
        assert!(matches!(make_texture(s, 8, missing, || Resolved::No), TextureMade::Null));
        assert_eq!(table.find(missing, false, 0, |c, _| c), None);
        // A view that could not be made (a depth texture with no twin): the null, not cached.
        let depth = texture_key(4);
        let serial = w.remake(4);
        s.begin(9);
        let made = s.texture_view(9, depth, true, 0, (true, 4), NullKind::texture_uav(4), Resolved::Ready(serial, serial), |_, _| false);
        assert!(matches!(made, TextureMade::Null));
        assert_eq!(w.slot(9), null_slot(NullKind::texture_uav(4)));
        assert_eq!(table.find(depth, false, 0, |c, _| c), None);
        // Not keyed (or no key cache): made in place, nothing cached.
        let in_place = texture_key(5);
        let serial = w.remake(5);
        s.begin(10);
        let made = s.texture_view(10, in_place, false, 0, (false, 4), NullKind::texture_srv(4), Resolved::Ready(serial, serial), |slot, &t| {
            assert_eq!(slot, None);
            w.write(slot, 10, in_place, t);
            true
        });
        assert_eq!(shown(&made), Some(serial));
        assert_eq!(w.slot(10), texture_slot(in_place, serial));
        assert_eq!(table.find(in_place, false, 0, |c, _| c), None);
    }

    /// C1: many threads make texture slots while textures are let go and
    /// made again: a slot never shows another record's view, nor a texture
    /// older than the one its record named when the make began, and a hit
    /// always keeps what it shows.
    #[test]
    fn texture_views_stay_exact_while_textures_come_and_go() {
        const THREADS: u32 = 8;
        const KEYS: u32 = 48;
        const ROUNDS: u32 = 20_000;
        let mut book = warm(THREADS << STRIPE_BITS, 0, 0);
        // (Few slots in the cache: shards fill and start afresh too.)
        book.table = Some(KeyTable::new(64 * 8));
        let w = Textured::new(THREADS << STRIPE_BITS, 64 * 8, KEYS);
        for id in 0..KEYS {
            w.remake(id);
        }
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            let (w, book, stop) = (&w, &book, &stop);
            // (Stopped however the workers end: a worker's failed check must
            // fail the test, not leave this thread spinning.)
            struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let _stop = Stop(stop);
            sc.spawn(move || {
                let mut n = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    n = n.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    let id = n >> 8 & 0xffff;
                    if n & 1 == 0 {
                        w.let_go(id % KEYS);
                    } else {
                        w.remake(id % KEYS);
                    }
                    std::thread::sleep(std::time::Duration::from_micros(20));
                }
            });
            let workers: Vec<_> = (0..THREADS)
                .map(|t| {
                    sc.spawn(move || {
                        let s = &mut Session::new(book, w);
                        let mut n = t + 1;
                        let (mut hits, mut shown_n) = (0u64, 0u64);
                        for r in 0..ROUNDS {
                            n = n.wrapping_mul(1_103_515_245).wrapping_add(12345);
                            let id = (n >> 8) % KEYS;
                            let key = texture_key(id);
                            // (Its own stripe of slots: what it reads back is its own write.)
                            let index = t << STRIPE_BITS | r % 512;
                            let before = w.current[id as usize].load(Ordering::SeqCst);
                            let hit = std::cell::Cell::new(true);
                            let made = make_texture(s, index, key, || {
                                hit.set(false);
                                let now = w.current[id as usize].load(Ordering::SeqCst);
                                if now & GONE != 0 { Resolved::No } else { Resolved::Ready(now, now) }
                            });
                            match made {
                                TextureMade::Shown(serial) => {
                                    shown_n += 1;
                                    hits += u64::from(hit.get());
                                    let slot = w.slot(index);
                                    assert_eq!(slot, texture_slot(key, serial), "round {r}: another record's or texture's view");
                                    assert_eq!(serial >> 16, id);
                                    assert!(serial & GEN >= before & GEN, "round {r}: an older texture ({serial:#x} < {before:#x})");
                                    assert_eq!(w.kept(index), Some(serial));
                                }
                                _ => assert_eq!(w.slot(index), null_slot(NullKind::texture_srv(4))),
                            }
                        }
                        (hits, shown_n)
                    })
                })
                .collect();
            let (mut hits, mut shown_n) = (0, 0);
            for h in workers {
                let (a, b) = h.join().unwrap();
                hits += a;
                shown_n += b;
            }
            stop.store(true, Ordering::Relaxed);
            assert!(hits > 0 && hits < shown_n, "hits {hits} of {shown_n}");
        });
    }
}
