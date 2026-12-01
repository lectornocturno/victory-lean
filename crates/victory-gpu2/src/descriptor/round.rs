//! The parts of a sync round that need no host: what a host slot is known
//! to show (`shown`), the null kinds, and the walls of the last second's
//! syncs. Pure, so it is tested natively (`host.rs`, `sync.rs` and `make.rs`
//! are Windows-only).

/// A host slot's shown-state when the sync does not know what it shows: any
/// view, or anything written by a path that is not a typed null.
pub(crate) const UNKNOWN: u64 = 0;

/// Every null descriptor the sync writes (`make::null_*`), by kind. Two
/// slots with the same kind hold the same host descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NullKind {
    /// A plain point sampler (sampler heaps).
    Sampler,
    /// A null constant buffer view.
    Cbv,
    /// A null raw buffer view.
    BufferSrv,
    /// A null unordered buffer view.
    BufferUav,
    /// A null unordered texture view of this (normalised) dimension.
    TextureUav(u8),
    /// A null texture view of this (normalised) dimension.
    TextureSrv(u8),
}

/// The unordered view dimensions `make::null_uav` tells apart (the host's
/// numbers: 1D, 1D array, 2D, 2D array, 3D); every other reads as 2D.
pub(crate) const UAV_DIMENSIONS: [u8; 5] = [2, 3, 4, 5, 8];

impl NullKind {
    /// The null a slot holding no view shows (`make::null_view`: a 2D texture view).
    pub(crate) const VIEW: NullKind = NullKind::TextureSrv(4);

    /// The null texture view `make::null_texture` makes for a title dimension.
    pub(crate) fn texture_srv(dimension: u32) -> NullKind {
        NullKind::TextureSrv(if (2..=10).contains(&dimension) { dimension as u8 } else { 4 })
    }

    /// The null unordered texture view `make::null_uav` makes for a title dimension.
    pub(crate) fn texture_uav(dimension: u32) -> NullKind {
        NullKind::TextureUav(if UAV_DIMENSIONS.contains(&(dimension.min(255) as u8)) { dimension as u8 } else { 4 })
    }

    /// The kind's number, never 0 (0 is [`UNKNOWN`]'s).
    pub(crate) fn code(self) -> u8 {
        match self {
            NullKind::Sampler => 1,
            NullKind::Cbv => 2,
            NullKind::BufferSrv => 3,
            NullKind::BufferUav => 4,
            NullKind::TextureUav(d) => 16 + d,
            NullKind::TextureSrv(d) => 32 + d,
        }
    }

    /// The kind with this [`code`](Self::code).
    pub(crate) fn of_code(code: u8) -> Option<NullKind> {
        let kind = match code {
            1 => NullKind::Sampler,
            2 => NullKind::Cbv,
            3 => NullKind::BufferSrv,
            4 => NullKind::BufferUav,
            16..=31 => NullKind::TextureUav(code - 16),
            32..=63 => NullKind::TextureSrv(code - 32),
            _ => return None,
        };
        Some(kind)
    }

    /// Every kind a view heap can show (not the sampler), in the order of
    /// [`NullKind::index`].
    pub(crate) fn views() -> Vec<NullKind> {
        let mut all = vec![NullKind::Cbv, NullKind::BufferSrv, NullKind::BufferUav];
        all.extend(UAV_DIMENSIONS.iter().map(|&d| NullKind::TextureUav(d)));
        all.extend((2..=10).map(NullKind::TextureSrv));
        all
    }

    /// The kind's place among [`NullKind::views`] (the sampler: 0, alone in its heap).
    pub(crate) fn index(self) -> usize {
        match self {
            NullKind::Sampler | NullKind::Cbv => 0,
            NullKind::BufferSrv => 1,
            NullKind::BufferUav => 2,
            NullKind::TextureUav(d) => 3 + UAV_DIMENSIONS.iter().position(|&x| x == d).unwrap_or(2),
            NullKind::TextureSrv(d) => 3 + UAV_DIMENSIONS.len() + usize::from(d.clamp(2, 10) - 2),
        }
    }
}

/// The null a slot holds after `plan` was made there, if it holds one
/// (`is_view`: the make gave a view). What `make::make` and `HostHeap::make`
/// write for each plan that does not become a view: no view (the null view,
/// or the plain sampler in a sampler heap), a refused plan's null of its
/// kind, a texture not shown (views off, no host copy, waiting for its
/// upload), memory not in the mirror, a typed view off its element.
pub(crate) fn null_kind(plan: &super::plan::Plan, is_view: bool, sampler_heap: bool) -> Option<NullKind> {
    use super::plan::Plan;
    if is_view {
        return None;
    }
    Some(match *plan {
        Plan::Nothing if sampler_heap => NullKind::Sampler,
        Plan::Nothing => NullKind::VIEW,
        Plan::Refused { unordered: true, buffer: true, .. } => NullKind::BufferUav,
        Plan::Refused { unordered: true, buffer: false, .. } => NullKind::texture_uav(0),
        Plan::Refused { buffer: true, .. } => NullKind::BufferSrv,
        Plan::Refused { .. } => NullKind::Cbv,
        Plan::Texture { unordered: true, dimension } => NullKind::texture_uav(dimension),
        Plan::Texture { dimension, .. } => NullKind::texture_srv(dimension),
        Plan::Constant { as_raw: true, .. } => NullKind::BufferSrv,
        Plan::Constant { .. } => NullKind::Cbv,
        Plan::Buffer { unordered: true, .. } => NullKind::BufferUav,
        Plan::Buffer { .. } => NullKind::BufferSrv,
        // (A sampler is always made.)
        Plan::Sampler(_) | Plan::ConsoleSampler(_) => return None,
    })
}

/// The shown-state of a slot that holds the null `kind` with strides word
/// `stride`. Never [`UNKNOWN`].
pub(crate) fn shown(kind: NullKind, stride: u32) -> u64 {
    u64::from(kind.code()) << 32 | u64::from(stride)
}

/// Whether a slot that shows `shows` must be written to hold the null `kind`
/// with strides word `stride`: its new shown-state, or `None` when it shows
/// exactly that null and word already (no host write at all). A slot whose
/// state is [`UNKNOWN`] is always written.
pub(crate) fn null_write(shows: u64, kind: NullKind, stride: u32) -> Option<u64> {
    let want = shown(kind, stride);
    (shows != want).then_some(want)
}

/// One hash of a description: its resource and its words, two words a step
/// (the description cache hashed 60 bytes one at a time, twice a make).
pub(crate) fn hash_words(resource: u64, words: &[u32]) -> u64 {
    const K: u64 = 0x51_7c_c1_b7_27_22_0a_95;
    let mut h = resource.wrapping_mul(K);
    for pair in words.chunks(2) {
        let n = u64::from(pair[0]) | u64::from(pair.get(1).copied().unwrap_or(0)) << 32;
        h = (h.rotate_left(5) ^ n).wrapping_mul(K);
    }
    // (A product's low bits depend on low bits only, and the map picks its
    // buckets by them: fold the high bits in.)
    let h = (h ^ h >> 32).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^ h >> 29
}

/// A hasher for keys that carry their own hash (`write_u64` once).
#[derive(Default)]
pub(crate) struct Carried(u64);

impl std::hash::Hasher for Carried {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(b);
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

/// The hasher of the key cache's maps: a record key (and the heap kind) is
/// two multiplications, not the default hasher's rounds over nine bytes
/// (most of a look-up's cost before). Every bit of the key reaches the
/// high bits and the low bits (the map's tags and buckets).
#[derive(Default)]
pub(crate) struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        let h = self.0.wrapping_mul(0xD6E8_FEB8_6659_FD93);
        h ^ h >> 32
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u8(b);
        }
    }
    fn write_u8(&mut self, n: u8) {
        self.0 = (self.0 ^ u64::from(n)).rotate_left(23).wrapping_add(0x9E37_79B9_7F4A_7C15);
    }
    fn write_u64(&mut self, n: u64) {
        let h = (self.0 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ h >> 29;
    }
}

type KeyMap<V> = std::collections::HashMap<(u64, bool), V, std::hash::BuildHasherDefault<KeyHasher>>;

/// What the key cache holds for a record key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cached {
    /// A view (or sampler): the slot of the cache's own heap its descriptor
    /// is in. Valid while no region left the mirror since it was made.
    View(u32),
    /// The record makes no view whatever the mirror holds (its view is gone,
    /// is of the other heap kind, or is refused): this null.
    Null(NullKind),
    /// A texture view while texture views are off: this null, and the slot
    /// is kept among those wanting a texture.
    Texture(NullKind),
    /// A made texture view (texture views on): the slot of the cache's own
    /// heap its descriptor is in, and the host texture it shows. Valid only
    /// while that texture is still the one 2.5 holds for its key: the hit
    /// asks 2.5 for the texture by serial (`HostWrite::show_texture`), and a
    /// texture let go and made again has a new serial. Never in the memo:
    /// a hit must make its slot keep the texture, which a plain copy does not.
    Shown(u32, TextureMark),
}

/// What a made texture view in the key cache shows: the host texture's
/// serial (2.5 hands out a new one at every make, so a texture let go and
/// made again is another), and the view's kind and dimension (the slot
/// keeps them, for the null written if the texture goes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextureMark {
    pub serial: u32,
    pub unordered: bool,
    pub dimension: u32,
}

/// A key's view in the cache: the slot of the cache's heap, the strides
/// word, and for a made texture view what it shows.
#[derive(Clone, Copy)]
struct ViewEntry {
    slot: u32,
    stride: u32,
    texture: Option<TextureMark>,
}

/// Host results by record key, in shards: one look-up in place of the
/// record table's lock, the plan, the mirror look-up and the description's
/// hash. The descriptor copy of a hit is made by the caller **under the
/// shard's lock** ([`KeyTable::find`]): an entry's slot is not handed to
/// another key while it is copied from.
///
/// Keyed by the heap kind too: a sampler record in a view heap (or a view
/// record in a sampler heap) is no view there, and must never find the
/// other kind's descriptor.
///
/// In front of the shards, the **memo** ([`KeyTable::peek`]): what the
/// shards answered, read without a lock and without a locked instruction.
/// A locked instruction between two descriptor copies costs more than the
/// look-up itself: the host's copies are streaming stores, and every lock
/// taken flushes the half-filled line of the copy before it (measured
/// natively: ~55 ns a slot, `book::tests::benchmark_slot_bookkeeping`). The
/// shards stay the truth: the memo only holds what a look-up under the
/// lock found or put, with the stamp that says while it holds.
pub(crate) struct KeyTable {
    shards: Vec<Padded<std::sync::Mutex<KeyShard>>>,
    /// Per shard: how many times its slots were handed out afresh (a
    /// region left, or it was full). Moved under the shard's lock, before
    /// any slot is made again; a memo entry of a view holds while this is
    /// what it was when the entry was written.
    generations: Box<[std::sync::atomic::AtomicU64]>,
    memo: Box<[MemoSet]>,
}

/// On cache lines of its own (a shard's lock and maps: the round's threads
/// take different shards at the same time).
#[repr(align(128))]
struct Padded<T>(T);

struct KeyShard {
    /// (Record key, sampler heap) → the view in the cache's heap.
    views: KeyMap<ViewEntry>,
    /// (Record key, sampler heap) → (null or texture null, strides word):
    /// these do not depend on the mirror, and outlive region changes.
    nulls: KeyMap<(Cached, u32)>,
    free: Vec<u32>,
    all: std::ops::Range<u32>,
    /// The regions epoch (`memory::REGIONS_EPOCH`) the views were made at.
    epoch: u64,
}

const KEY_SHARDS: usize = 64;

/// Two entries of the memo, on one cache line, written under `version` (a
/// sequence lock: odd while a writer is in; a reader that saw it move reads
/// nothing).
#[repr(align(64))]
#[derive(Default)]
struct MemoSet {
    version: std::sync::atomic::AtomicU64,
    ways: [MemoWay; 2],
}

#[derive(Default)]
struct MemoWay {
    key: std::sync::atomic::AtomicU64,
    /// 0: empty. Bits 0-31 the strides word, 32-55 the slot of the cache's
    /// heap (a view) or the null's code, 56-57 what it is (1 a view, 2 a
    /// null, 3 a texture null), 58 the heap kind (a sampler heap).
    value: std::sync::atomic::AtomicU64,
    /// A view: the regions epoch and the shard's generation it was found
    /// at (32 bits each); it holds while both are the same.
    stamp: std::sync::atomic::AtomicU64,
}

fn memo_value(cached: Cached, stride: u32, sampler: bool) -> u64 {
    let (what, payload) = match cached {
        Cached::View(slot) => (1u64, u64::from(slot)),
        Cached::Null(kind) => (2, u64::from(kind.code())),
        Cached::Texture(kind) => (3, u64::from(kind.code())),
        // (Never noted: `KeyTable::note`.)
        Cached::Shown(..) => (0, 0),
    };
    u64::from(stride) | (payload & 0xff_ffff) << 32 | what << 56 | u64::from(sampler) << 58
}

fn memo_stamp(regions: u64, generation: u64) -> u64 {
    regions << 32 | generation & 0xffff_ffff
}

impl KeyTable {
    /// A table over `slots` descriptor slots of the cache's own heap.
    pub(crate) fn new(slots: u32) -> KeyTable {
        let per = slots / KEY_SHARDS as u32;
        KeyTable {
            shards: (0..KEY_SHARDS as u32)
                .map(|s| {
                    Padded(std::sync::Mutex::new(KeyShard {
                        views: Default::default(),
                        nulls: Default::default(),
                        free: (s * per..(s + 1) * per).rev().collect(),
                        all: s * per..(s + 1) * per,
                        epoch: 0,
                    }))
                })
                .collect(),
            generations: (0..KEY_SHARDS).map(|_| Default::default()).collect(),
            // (A set for every four slots: the keys in use at once fit with
            // few sets holding more than their two.)
            memo: (0..(slots as usize / 4).next_power_of_two().max(64)).map(|_| MemoSet::default()).collect(),
        }
    }

    fn shard_of(key: u64) -> usize {
        (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize % KEY_SHARDS
    }

    fn memo_of(&self, key: u64) -> &MemoSet {
        &self.memo[(key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 24) as usize & (self.memo.len() - 1)]
    }

    /// The shard of `key` (and which it is), its views dropped if a region
    /// left since they were made (`regions`: the regions epoch now).
    fn shard(&self, key: u64, regions: u64) -> (std::sync::MutexGuard<'_, KeyShard>, usize) {
        let i = Self::shard_of(key);
        let mut s = self.shards[i].0.lock().unwrap_or_else(|e| e.into_inner());
        if s.epoch < regions {
            s.epoch = regions;
            self.afresh(&mut s, i);
        }
        (s, i)
    }

    /// The shard's slots are handed out afresh (under its lock): its
    /// generation moves first, so no memo entry of its views holds any more
    /// when a slot is made again.
    fn afresh(&self, s: &mut KeyShard, i: usize) {
        self.generations[i].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        s.views.clear();
        s.free = s.all.clone().rev().collect();
    }

    /// Notes in the memo what the shard (locked by the caller) holds for
    /// `key`. Left out when another writer is in the set (the next look-up
    /// under the lock notes it).
    fn note(&self, key: u64, sampler: bool, cached: Cached, stride: u32, epoch: u64, shard: usize) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
        if matches!(cached, Cached::Shown(..)) {
            return;
        }
        let set = self.memo_of(key);
        let v = set.version.load(Acquire);
        if v & 1 != 0 || set.version.compare_exchange(v, v + 1, AcqRel, Acquire).is_err() {
            return;
        }
        let value = memo_value(cached, stride, sampler);
        // The key's own entry (of this heap kind), else an empty one, else
        // one in turn.
        let same = |w: &MemoWay| w.key.load(Relaxed) == key && w.value.load(Relaxed) >> 58 & 1 == u64::from(sampler);
        let way = set.ways.iter().position(same).or_else(|| set.ways.iter().position(|w| w.value.load(Relaxed) == 0)).unwrap_or((v >> 1) as usize & 1);
        let way = &set.ways[way];
        way.key.store(key, Relaxed);
        way.value.store(value, Relaxed);
        way.stamp.store(memo_stamp(epoch, self.generations[shard].load(Acquire)), Relaxed);
        set.version.store(v + 2, Release);
    }

    /// What the memo holds for `key` in a heap of this kind, handed to
    /// `copy` (with its strides word) **without a lock**: `None` when it
    /// holds nothing that is sure (the caller then asks [`find`](Self::find),
    /// under the lock). A view's descriptor is copied from a slot no lock
    /// keeps: the shard's generation is read before and after the copy, and
    /// if the slots were handed out afresh meanwhile the answer is `None`
    /// (`copy` did run, and what it copied may be another key's descriptor
    /// or a torn one: `find`, called next, copies over it, or finds nothing
    /// (a shard handed out afresh does not know the key any more), and the
    /// caller's plan path must then write the slot. `copy` therefore notes
    /// the slot as showing "unknown" before it writes it:
    /// `book::Session::quick`).
    pub(crate) fn peek<R>(&self, key: u64, sampler: bool, regions: u64, copy: impl FnOnce(Cached, u32) -> R) -> Option<R> {
        use std::sync::atomic::Ordering::{Acquire, Relaxed, SeqCst};
        let set = self.memo_of(key);
        let v = set.version.load(Acquire);
        if v & 1 != 0 {
            return None;
        }
        let way = set.ways.iter().find(|w| w.key.load(Relaxed) == key && w.value.load(Relaxed) >> 58 & 1 == u64::from(sampler))?;
        let (value, stamp) = (way.value.load(Relaxed), way.stamp.load(Relaxed));
        // (One entry, read whole: no writer came in between.)
        if set.version.load(Acquire) != v || value >> 58 & 1 != u64::from(sampler) {
            return None;
        }
        let (stride, payload) = (value as u32, (value >> 32 & 0xff_ffff) as u32);
        match value >> 56 & 3 {
            1 => {
                let generation = &self.generations[Self::shard_of(key)];
                if stamp != memo_stamp(regions, generation.load(SeqCst)) {
                    return None;
                }
                let r = copy(Cached::View(payload), stride);
                (stamp == memo_stamp(regions, generation.load(SeqCst))).then_some(r)
            }
            // Nulls do not depend on the mirror or on a slot: they hold.
            2 => Some(copy(Cached::Null(NullKind::of_code(payload as u8)?), stride)),
            3 => Some(copy(Cached::Texture(NullKind::of_code(payload as u8)?), stride)),
            _ => None,
        }
    }

    /// What is cached for `key` in a heap of this kind, handed to `copy`
    /// (with its strides word) while the shard's lock is held.
    /// A made texture view is handed over as [`Cached::Shown`] and not noted
    /// in the memo.
    pub(crate) fn find<R>(&self, key: u64, sampler: bool, regions: u64, copy: impl FnOnce(Cached, u32) -> R) -> Option<R> {
        let (s, i) = self.shard(key, regions);
        if let Some(&ViewEntry { slot, stride, texture }) = s.views.get(&(key, sampler)) {
            let cached = texture.map_or(Cached::View(slot), |mark| Cached::Shown(slot, mark));
            self.note(key, sampler, cached, stride, s.epoch, i);
            return Some(copy(cached, stride));
        }
        let &(cached, stride) = s.nulls.get(&(key, sampler))?;
        self.note(key, sampler, cached, stride, s.epoch, i);
        Some(copy(cached, stride))
    }

    /// Makes the view of `key` once, in a slot of the cache's heap, and
    /// copies it from there: `make(slot, fresh)` runs under the shard's lock
    /// (`fresh`: the slot is new and must be made first; else the key was
    /// put meanwhile and the slot is only copied from) and says whether the
    /// entry is kept (a view was made). `regions`: the regions epoch read
    /// **before** the mirror was looked up for it; an entry made before a
    /// region left is not kept. `None`: no slot to make it in (the caller
    /// makes it in place).
    pub(crate) fn put_view<R>(&self, key: u64, sampler: bool, regions: u64, stride: u32, make: impl FnOnce(u32, bool) -> (bool, R)) -> Option<R> {
        let (mut s, i) = self.shard(key, regions);
        match s.views.get(&(key, sampler)) {
            Some(&ViewEntry { slot, texture: None, .. }) => return Some(make(slot, false).1),
            // (A key's plan does not change, so a key held as a made texture
            // view is not put as another view; were it, the texture entry
            // goes and the view is made afresh.)
            Some(&ViewEntry { texture: Some(_), .. }) => self.drop_view(&mut s, key, sampler),
            None => {}
        }
        if s.free.is_empty() {
            // Full: the shard starts afresh (slots that copied from it hold
            // their own descriptors).
            self.afresh(&mut s, i);
        }
        let slot = s.free.pop()?;
        let (keep, r) = make(slot, true);
        // (A shard that moved on to a later epoch: the view was made of a
        // mirror place looked up before a region left.)
        if keep && s.epoch == regions {
            s.views.insert((key, sampler), ViewEntry { slot, stride, texture: None });
            self.note(key, sampler, Cached::View(slot), stride, s.epoch, i);
        } else {
            s.free.push(slot);
        }
        Some(r)
    }

    /// Removes `key`'s view entry and frees its slot (under the shard's
    /// lock). Only for made texture views: their slots are never in the
    /// memo, so no copy without the lock can be reading the slot freed.
    fn drop_view(&self, s: &mut KeyShard, key: u64, sampler: bool) {
        if let Some(e) = s.views.remove(&(key, sampler)) {
            debug_assert!(e.texture.is_some());
            s.free.push(e.slot);
        }
    }

    /// Makes the texture view of `key` showing the texture `mark` names
    /// once, in a slot of the cache's heap, and copies it from there:
    /// `make(slot, fresh)` runs under the shard's lock (`fresh`: the slot
    /// must be made first; else the key holds this very texture's view
    /// already, put meanwhile, and the slot is only copied from) and says
    /// whether the entry is kept (a view was made). An entry of the key that
    /// shows another texture (one let go and made again: a new serial) is
    /// made over, in its own slot. Texture views do not depend on the
    /// mirror: the regions epoch only drops them with the shard's other
    /// views. Never noted in the memo. `None`: no slot to make it in.
    pub(crate) fn put_texture<R>(&self, key: u64, regions: u64, stride: u32, mark: TextureMark, make: impl FnOnce(u32, bool) -> (bool, R)) -> Option<R> {
        let (mut s, i) = self.shard(key, regions);
        let slot = match s.views.get(&(key, false)) {
            Some(&ViewEntry { slot, texture: Some(m), .. }) if m == mark => return Some(make(slot, false).1),
            // Another texture's view (or, were the key's plan to change, a
            // mirror view: then its memo entries must go first, so it is
            // dropped with the shard's generation moved).
            Some(&ViewEntry { slot, texture: Some(_), .. }) => Some(slot),
            Some(&ViewEntry { texture: None, .. }) => {
                self.afresh(&mut s, i);
                None
            }
            None => None,
        };
        let slot = match slot {
            Some(slot) => slot,
            None => {
                if s.free.is_empty() {
                    self.afresh(&mut s, i);
                }
                s.free.pop()?
            }
        };
        let (keep, r) = make(slot, true);
        if keep {
            s.views.insert((key, false), ViewEntry { slot, stride, texture: Some(mark) });
        } else {
            s.views.remove(&(key, false));
            s.free.push(slot);
        }
        Some(r)
    }

    /// Forgets `key`'s made texture view if it still shows the texture with
    /// `serial` (the hit found that texture gone: let go, or made again).
    pub(crate) fn forget_texture(&self, key: u64, regions: u64, serial: u32) {
        let (mut s, _) = self.shard(key, regions);
        if s.views.get(&(key, false)).is_some_and(|e| e.texture.is_some_and(|m| m.serial == serial)) {
            self.drop_view(&mut s, key, false);
        }
    }

    /// `key` makes no view in a heap of this kind, whatever the mirror holds.
    pub(crate) fn put_null(&self, key: u64, sampler: bool, regions: u64, cached: Cached, stride: u32) {
        debug_assert!(!matches!(cached, Cached::View(_)));
        let (mut s, i) = self.shard(key, regions);
        if s.nulls.len() >= s.all.len().max(1) {
            s.nulls.clear();
        }
        s.nulls.insert((key, sampler), (cached, stride));
        self.note(key, sampler, cached, stride, s.epoch, i);
    }
}

/// The records of a heap (`count` of them, `step` bytes each, the first at
/// `start`) with a byte in any dirty 4 KiB part of the dirty tiles `parts`:
/// record index ranges `[first, end)`, in order, disjoint and not touching.
/// Cut **by record index**: a record across a part or tile boundary is in
/// exactly one range and is read from its first byte, wherever the heap
/// starts (so a record with only its tail in a dirty part is compared
/// whole, once).
pub(crate) fn record_ranges(start: u64, step: u64, count: u32, parts: &[crate::memory::TileParts]) -> Vec<(u32, u32)> {
    let end = start + step * u64::from(count);
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (from, to) in parts.iter().flat_map(|p| p.ranges()) {
        let (a, b) = (from.max(start), to.min(end));
        if a >= b {
            continue;
        }
        out.push((((a - start) / step) as u32, (b - start).div_ceil(step).min(u64::from(count)) as u32));
    }
    out.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(out.len());
    for (a, b) in out {
        match merged.last_mut() {
            Some((_, e)) if a <= *e => *e = (*e).max(b),
            _ => merged.push((a, b)),
        }
    }
    merged
}

/// `ranges` (record index ranges, in order) cut into **grains** of `n`
/// records each (the last may hold fewer): the jobs of a round. A grain
/// takes records across ranges, so many small dirty ranges make few jobs and
/// one large range makes several; each grain's pieces are contiguous record
/// ranges (one read each), and every record is in exactly one grain.
pub(crate) fn grains(ranges: &[(u32, u32)], n: u32) -> Vec<Vec<(u32, u32)>> {
    let n = n.max(1);
    let mut out: Vec<Vec<(u32, u32)>> = Vec::new();
    let mut room = 0;
    for &(a, b) in ranges {
        let mut at = a;
        while at < b {
            if room == 0 {
                out.push(Vec::new());
                room = n;
            }
            let to = at.saturating_add(room).min(b);
            out.last_mut().expect("pushed above").push((at, to));
            room -= to - at;
            at = to;
        }
    }
    out
}

/// `parts` without the parts of `seen` (both in address order, a tile once
/// each): what a harvest found dirty by itself, when `seen` are the parts
/// only a pre-round found. Tiles left with no part are left out.
pub(crate) fn parts_minus(parts: &[crate::memory::TileParts], seen: &[crate::memory::TileParts]) -> Vec<crate::memory::TileParts> {
    let mut out = Vec::with_capacity(parts.len());
    let mut k = 0;
    for p in parts {
        while k < seen.len() && seen[k].address < p.address {
            k += 1;
        }
        let mask = if k < seen.len() && seen[k].address == p.address { p.mask & !seen[k].mask } else { p.mask };
        if mask != 0 {
            out.push(crate::memory::TileParts { address: p.address, mask });
        }
    }
    out
}

/// Record index ranges in any order, as ranges in order that neither
/// overlap nor touch.
fn ranges_joined(mut all: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    all.retain(|&(a, b)| a < b);
    all.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(all.len());
    for (a, b) in all {
        match out.last_mut() {
            Some((_, e)) if a <= *e => *e = (*e).max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Every record of `a` or `b` (record index ranges), in order.
pub(crate) fn ranges_union(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    if b.is_empty() {
        return a.to_vec();
    }
    ranges_joined(a.iter().chain(b).copied().collect())
}

/// The records of `a` (in order, disjoint) that are in no range of `done`
/// (any order): what a round that did `done` leaves of `a`.
pub(crate) fn ranges_minus(a: &[(u32, u32)], done: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    let done = ranges_joined(done);
    let mut out = Vec::new();
    let mut k = 0;
    for &(mut from, to) in a {
        while k < done.len() && done[k].1 <= from {
            k += 1;
        }
        let mut j = k;
        while from < to {
            match done.get(j) {
                Some(&(d0, d1)) if d0 < to => {
                    if d0 > from {
                        out.push((from, d0));
                    }
                    from = from.max(d1);
                    j += 1;
                }
                _ => {
                    out.push((from, to));
                    break;
                }
            }
        }
    }
    out
}

/// One job of a sync's round. Any thread of the pool takes any job: no two
/// jobs make one slot from different reads of one kind (records are cut by
/// index, so each has one compare job; slots asked by API are left out of
/// the compare), and a slot job reads its record under the slot's lock.
pub(crate) enum Job {
    /// Compare the records of these index ranges of `work`'s heap with the
    /// keys their host slots were made from, and make those that differ.
    Compare { work: usize, pieces: Vec<(u32, u32)> },
    /// Make these slots of `work`'s heap, each read under its lock
    /// (`force`: whatever its key; `api`: slots written by API).
    Slots { work: usize, slots: Vec<u32>, force: bool, api: bool },
}

/// The jobs of a round of `shape`: per heap with work (`work`: its number),
/// its record ranges cut into grains, and its slot lists (with `force` and
/// `api`) cut into chunks.
pub(crate) fn jobs(compares: Vec<(usize, Vec<(u32, u32)>)>, slots: Vec<(usize, Vec<u32>, bool, bool)>, shape: Shape) -> Vec<Job> {
    let mut jobs: Vec<Job> = Vec::new();
    for (work, ranges) in compares {
        jobs.extend(grains(&ranges, shape.grain).into_iter().map(|pieces| Job::Compare { work, pieces }));
    }
    for (work, list, force, api) in slots {
        jobs.extend(list.chunks(shape.slots.max(1) as usize).map(|c| Job::Slots { work, slots: c.to_vec(), force, api }));
    }
    jobs
}

/// What a round's jobs did and did not get done, for one heap with work.
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Kept {
    /// Record ranges compared to the end of their job: they leave the
    /// heap's `left` ranges (everything else stays there).
    pub compared: Vec<(u32, u32)>,
    /// Slots written by API whose job was not done: back into the heap's
    /// `asked` set (the next round takes them).
    pub asked: Vec<u32>,
    /// Slots to make whatever their key whose job was not done: into the
    /// host heap's `redo` set (the next harvest's sync makes them).
    pub redo: Vec<u32>,
}

/// [`undone`]'s answer.
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Undone {
    /// By heap with work.
    pub works: Vec<Kept>,
    /// Records of compare jobs not done; slots of slot jobs not done.
    pub left_records: u64,
    pub put_back: u64,
}

/// What is kept of a round of `jobs` over `works` heaps, of which those
/// with `done` set ran to their end (a job a pre-round did not begin because
/// a harvest was asked for, or one that panicked, did not): nothing a job
/// held is lost.
pub(crate) fn undone(works: usize, jobs: &[Job], done: &[std::sync::atomic::AtomicBool]) -> Undone {
    let mut out = Undone { works: (0..works).map(|_| Kept::default()).collect(), ..Undone::default() };
    for (job, done) in jobs.iter().zip(done) {
        let done = done.load(std::sync::atomic::Ordering::Acquire);
        match job {
            Job::Compare { work, pieces } if done => out.works[*work].compared.extend_from_slice(pieces),
            Job::Compare { pieces, .. } => out.left_records += pieces.iter().map(|&(a, b)| u64::from(b - a)).sum::<u64>(),
            Job::Slots { .. } if done => {}
            Job::Slots { work, slots, api, .. } => {
                out.put_back += slots.len() as u64;
                let kept = &mut out.works[*work];
                if *api { &mut kept.asked } else { &mut kept.redo }.extend_from_slice(slots);
            }
        }
    }
    out
}

/// The slots a round made (by API, from bytes, retried), on the budget
/// line: a harvest's sync (`gate`) counts them in `HeapSyncSlots`, whose
/// pair is that sync's wall (`HeapSyncNs`); a pre-round in `HeapPreSlots`,
/// whose pair is the pre-rounds' wall (`HeapPreNs`). Never both: a slot
/// count beside a wall that did not make those slots reads as a gain.
pub(crate) fn count_made(gate: bool, made: u64) {
    use crate::budget::Counter;
    crate::budget::add(if gate { Counter::HeapSyncSlots } else { Counter::HeapPreSlots }, made);
}

/// How a sync's round is cut ([`shape`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shape {
    /// The harvest worker makes the whole round itself: the helpers are not woken.
    pub inline: bool,
    /// Records a compare job looks at.
    pub grain: u32,
    /// Slots a slot job makes.
    pub slots: u32,
}

/// A round the harvest worker makes alone when its work is estimated under
/// this (nanoseconds of one thread): waking the helpers is one condition
/// variable broadcast and seven threads coming back (measured in the
/// harness under Wine: 26-30 us a round before the first helper's job is
/// done), so a round shorter than about twice that is faster alone.
const INLINE_NS: u64 = 60_000;
/// The estimate's costs: a record looked at (one in three is made, at the
/// cut cost of a make), a slot of a slot list (read under its lock and
/// made, often by the plan path).
const RECORD_NS: u64 = 15;
const SLOT_NS: u64 = 300;
/// Jobs a thread of the pool should find in a round that is not made
/// alone: threads that come late, and jobs of uneven cost (a grain with
/// every record changed against one with none), still leave every thread
/// with work until the end.
const JOBS_A_THREAD: u64 = 4;

/// The shape of a round over `records` records to compare and `slots` slots
/// of slot lists, for a pool of `threads` threads (the caller counted), with
/// grains of at most `grain` records.
pub(crate) fn shape(records: u64, slots: u64, threads: usize, grain: u32) -> Shape {
    let threads = threads.max(1) as u64;
    let inline = threads == 1 || records * RECORD_NS + slots * SLOT_NS < INLINE_NS;
    if inline {
        // (One job a list: nothing to share out.)
        return Shape { inline, grain: grain.max(1), slots: 512 };
    }
    let jobs = threads * JOBS_A_THREAD;
    Shape {
        inline,
        grain: records.div_ceil(jobs).clamp(128, u64::from(grain.max(128))) as u32,
        slots: slots.div_ceil(jobs).clamp(32, 512) as u32,
    }
}

/// Record keys whose memory was not in the mirror when their slot was made
/// (the slot got the null of its kind), remembered until something becomes
/// locatable (`memory::locatable_epoch`): a new copy of such a record is one
/// look-up and its null, not the plan path again. With the mirror room full
/// no bind succeeds any more, and every copy of an unmirrored record would
/// otherwise plan, look the mirror up and fail at every sync.
pub(crate) struct UnmirroredKeys {
    shards: Vec<std::sync::Mutex<UnmirroredShard>>,
}

#[derive(Default)]
struct UnmirroredShard {
    /// The locatable epoch the entries were found unmirrored at.
    epoch: u64,
    /// Record key → (the null its slot gets, its strides word).
    keys: std::collections::HashMap<u64, (NullKind, u32)>,
}

const UNMIRRORED_SHARDS: usize = 16;
/// Keys a shard holds before it starts afresh.
const UNMIRRORED_PER_SHARD: usize = 8192;

impl UnmirroredKeys {
    pub(crate) fn new() -> UnmirroredKeys {
        UnmirroredKeys { shards: (0..UNMIRRORED_SHARDS).map(|_| Default::default()).collect() }
    }

    fn shard(&self, key: u64) -> std::sync::MutexGuard<'_, UnmirroredShard> {
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.shards[(h >> 60) as usize % UNMIRRORED_SHARDS].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The null `key`'s slots get, if it was found unmirrored at locatable
    /// epoch `now` (nothing became locatable since).
    pub(crate) fn get(&self, key: u64, now: u64) -> Option<(NullKind, u32)> {
        let s = self.shard(key);
        if s.epoch != now {
            return None;
        }
        s.keys.get(&key).copied()
    }

    /// `key` was found unmirrored; `epoch` is the locatable epoch read
    /// **before** the look-up that failed (one read after it could already
    /// count a bind the look-up did not see, and the key would then stay
    /// null past it).
    pub(crate) fn put(&self, key: u64, epoch: u64, kind: NullKind, stride: u32) {
        let mut s = self.shard(key);
        if s.epoch > epoch {
            // Found before something became locatable: no longer known.
            return;
        }
        if s.epoch < epoch || s.keys.len() >= UNMIRRORED_PER_SHARD {
            s.keys.clear();
            s.epoch = epoch;
        }
        s.keys.insert(key, (kind, stride));
    }
}

/// Whether the unmirrored slots of a heap are to be made again: only when
/// something became locatable since they were last retried (`retried_at`:
/// the epoch read at the start of that sync; `now`: at the start of this
/// one).
pub(crate) fn retry_unmirrored(retried_at: u64, now: u64) -> bool {
    retried_at != now
}

/// Sync walls of the last second, for their percentiles.
#[derive(Default)]
pub(crate) struct Walls {
    /// (when it ended, how long it took), nanoseconds, oldest first.
    samples: std::collections::VecDeque<(u64, u64)>,
}

/// The window [`Walls`] keeps.
const WINDOW_NS: u64 = 1_000_000_000;

impl Walls {
    pub(crate) const fn new() -> Walls {
        Walls { samples: std::collections::VecDeque::new() }
    }

    /// Notes a sync that ended at `at_ns` and took `wall_ns`.
    pub(crate) fn push(&mut self, at_ns: u64, wall_ns: u64) {
        self.samples.push_back((at_ns, wall_ns));
        while self.samples.front().is_some_and(|&(t, _)| t + WINDOW_NS < at_ns) {
            self.samples.pop_front();
        }
    }

    /// (p50, p90, how many) of the walls of the second before `now_ns`.
    pub(crate) fn percentiles(&self, now_ns: u64) -> (u64, u64, usize) {
        let mut walls: Vec<u64> = self.samples.iter().filter(|&&(t, _)| t + WINDOW_NS >= now_ns).map(|&(_, w)| w).collect();
        if walls.is_empty() {
            return (0, 0, 0);
        }
        walls.sort_unstable();
        let at = |p: usize| walls[((walls.len() * p).div_ceil(100)).clamp(1, walls.len()) - 1];
        (at(50), at(90), walls.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review 2 (sync.rs, the budget pair): the slots a pre-round makes
    /// are not counted beside the harvests' syncs' wall. (Nothing else
    /// adds to these two counters natively: the sync is the host's.)
    #[test]
    fn slots_made_by_pre_rounds_are_counted_apart_from_the_syncs() {
        use crate::budget::{Counter, total};
        let read = || (total(Counter::HeapSyncSlots), total(Counter::HeapPreSlots));
        let before = read();
        count_made(false, 14_000);
        assert_eq!(read(), (before.0, before.1 + 14_000), "a pre-round's slots: not in heap_sync_slots");
        count_made(true, 300);
        assert_eq!(read(), (before.0 + 300, before.1 + 14_000), "a harvest's sync: not in heap_pre_slots");
    }

    #[test]
    fn null_kinds_have_their_own_codes_and_places() {
        let mut all = NullKind::views();
        for (i, k) in all.iter().enumerate() {
            assert_eq!(k.index(), i, "{k:?}");
        }
        all.push(NullKind::Sampler);
        let codes: std::collections::HashSet<u8> = all.iter().map(|k| k.code()).collect();
        assert_eq!(codes.len(), all.len());
        assert!(!codes.contains(&0));
        // A kind with one strides word is one state; another word is another; none is "unknown".
        assert_eq!(shown(NullKind::BufferSrv, 12), shown(NullKind::BufferSrv, 12));
        assert_ne!(shown(NullKind::BufferSrv, 12), shown(NullKind::BufferSrv, 0));
        assert_ne!(shown(NullKind::BufferSrv, 0), shown(NullKind::BufferUav, 0));
        assert!(all.iter().all(|&k| shown(k, 0) != UNKNOWN));
    }

    #[test]
    fn null_dimensions_fold_as_the_makers_do() {
        // `make::null_texture`: 2..=10 kept, anything else 2D.
        assert_eq!(NullKind::texture_srv(0), NullKind::VIEW);
        assert_eq!(NullKind::texture_srv(11), NullKind::VIEW);
        assert_eq!(NullKind::texture_srv(9), NullKind::TextureSrv(9));
        // `make::null_uav`: 1D, 1D array, 2D array, 3D kept, anything else 2D.
        assert_eq!(NullKind::texture_uav(8), NullKind::TextureUav(8));
        assert_eq!(NullKind::texture_uav(3), NullKind::TextureUav(3));
        for other in [0, 1, 4, 6, 7, 9, 300] {
            assert_eq!(NullKind::texture_uav(other), NullKind::TextureUav(4), "{other}");
        }
    }

    #[test]
    fn the_null_of_each_plan() {
        use super::super::plan::{Form, Plan};
        let buffer = |unordered| Plan::Buffer { unordered, address: 0x1000, bytes: 64, form: Form::Raw, off: None };
        // A view is no null, whatever the plan.
        assert_eq!(null_kind(&buffer(false), true, false), None);
        assert_eq!(null_kind(&Plan::Sampler([0; 13]), false, true), None);
        // No view: the null view, or the plain sampler in a sampler heap.
        assert_eq!(null_kind(&Plan::Nothing, false, false), Some(NullKind::VIEW));
        assert_eq!(null_kind(&Plan::Nothing, false, true), Some(NullKind::Sampler));
        // Not in the mirror: the null of the view's kind.
        assert_eq!(null_kind(&buffer(false), false, false), Some(NullKind::BufferSrv));
        assert_eq!(null_kind(&buffer(true), false, false), Some(NullKind::BufferUav));
        assert_eq!(null_kind(&Plan::Constant { address: 0, bytes: 256, as_raw: false }, false, false), Some(NullKind::Cbv));
        assert_eq!(null_kind(&Plan::Constant { address: 0, bytes: 256, as_raw: true }, false, false), Some(NullKind::BufferSrv));
        // Refused, by kind.
        let refused = |unordered, buffer| Plan::Refused { unordered, buffer, why: "" };
        assert_eq!(null_kind(&refused(true, true), false, false), Some(NullKind::BufferUav));
        assert_eq!(null_kind(&refused(true, false), false, false), Some(NullKind::TextureUav(4)));
        assert_eq!(null_kind(&refused(false, true), false, false), Some(NullKind::BufferSrv));
        assert_eq!(null_kind(&refused(false, false), false, false), Some(NullKind::Cbv));
        // Textures not shown, by dimension.
        assert_eq!(null_kind(&Plan::Texture { unordered: false, dimension: 9 }, false, false), Some(NullKind::TextureSrv(9)));
        assert_eq!(null_kind(&Plan::Texture { unordered: true, dimension: 8 }, false, false), Some(NullKind::TextureUav(8)));
        assert_eq!(null_kind(&Plan::Texture { unordered: true, dimension: 0 }, false, false), Some(NullKind::TextureUav(4)));
    }

    /// A host slot as the sync sees it: what it holds (a view's id, or a
    /// null's shown-state) and what the sync believes it shows. Every write
    /// that is not a typed null stores unknown, as `HostHeap` does.
    struct Slot {
        holds: u64,
        shows: u64,
        writes: u32,
    }

    impl Slot {
        fn view(&mut self, id: u64) {
            self.holds = id;
            self.shows = UNKNOWN;
            self.writes += 1;
        }
        fn null(&mut self, kind: NullKind, stride: u32) {
            if let Some(s) = null_write(self.shows, kind, stride) {
                self.holds = s;
                self.shows = s;
                self.writes += 1;
            }
        }
    }

    #[test]
    fn a_null_is_not_written_twice_and_always_after_anything_else() {
        const VIEW: u64 = 1 << 60;
        let mut s = Slot { holds: shown(NullKind::VIEW, 0), shows: shown(NullKind::VIEW, 0), writes: 0 };
        // The heap starts null: data over a null slot writes nothing.
        s.null(NullKind::VIEW, 0);
        assert_eq!(s.writes, 0);
        // The judges' case: a cached view, then an unmirrored record, then
        // the same cached view again: the view is written again.
        s.view(VIEW);
        s.null(NullKind::BufferSrv, 4);
        assert_eq!(s.holds, shown(NullKind::BufferSrv, 4));
        s.view(VIEW);
        assert_eq!((s.holds, s.writes), (VIEW, 3));
        // A view, then data: the null is written (a view is "unknown").
        s.null(NullKind::VIEW, 0);
        assert_eq!((s.holds, s.writes), (shown(NullKind::VIEW, 0), 4));
        // The same null again (table scratch cleared every frame): no write.
        s.null(NullKind::VIEW, 0);
        assert_eq!(s.writes, 4);
        // Another null kind, or the same kind with another strides word: written.
        s.null(NullKind::TextureSrv(9), 0);
        s.null(NullKind::BufferSrv, 0);
        s.null(NullKind::BufferSrv, 12);
        assert_eq!((s.holds, s.writes), (shown(NullKind::BufferSrv, 12), 7));
        // A write by anything else (an evicted texture's null, a make in
        // place) is unknown: the next null is written whatever it is.
        s.view(shown(NullKind::BufferSrv, 12));
        s.null(NullKind::BufferSrv, 12);
        assert_eq!(s.writes, 9);
    }

    #[test]
    fn the_key_cache_is_keyed_by_heap_kind_and_keeps_nulls() {
        let t = KeyTable::new(64 * 4);
        let found = |key, sampler, regions| t.find(key, sampler, regions, |c, stride| (c, stride));
        assert_eq!(found(5, false, 0), None);
        // A sampler record (key 5): a sampler in a sampler heap, a null in a view heap.
        let slot = t.put_view(5, true, 0, 0, |slot, fresh| (fresh, slot)).unwrap();
        t.put_null(5, false, 0, Cached::Null(NullKind::VIEW), 0);
        assert_eq!(found(5, true, 0), Some((Cached::View(slot), 0)));
        assert_eq!(found(5, false, 0), Some((Cached::Null(NullKind::VIEW), 0)));
        // A buffer view (key 6) in the view heap; nothing in the sampler heap.
        let slot6 = t.put_view(6, false, 0, 12, |slot, _| (true, slot)).unwrap();
        assert_eq!(found(6, false, 0), Some((Cached::View(slot6), 12)));
        assert_eq!(found(6, true, 0), None);
        // Put again meanwhile (two slots of one key in one round): the same slot, not made again.
        assert_eq!(t.put_view(6, false, 0, 12, |slot, fresh| (true, (slot, fresh))), Some((slot6, false)));
        // A make that gave no view (unmirrored) is not kept.
        t.put_view(7, false, 0, 0, |_, _| (false, ())).unwrap();
        assert_eq!(found(7, false, 0), None);
        // A texture null (views off) with its own class.
        t.put_null(8, false, 0, Cached::Texture(NullKind::TextureSrv(9)), 0);
        assert_eq!(found(8, false, 0), Some((Cached::Texture(NullKind::TextureSrv(9)), 0)));
        // A region leaves: views go (their mirror place may change), nulls stay.
        assert_eq!(found(6, false, 1), None);
        assert_eq!(found(5, false, 1), Some((Cached::Null(NullKind::VIEW), 0)));
        assert_eq!(found(8, false, 1), Some((Cached::Texture(NullKind::TextureSrv(9)), 0)));
        // A view whose mirror place was looked up before the region left
        // (stamped with the epoch read then) is handed over but not kept.
        assert!(t.put_view(6, false, 0, 12, |_, fresh| (true, fresh)).unwrap());
        assert_eq!(found(6, false, 1), None);
        assert!(t.put_view(6, false, 1, 12, |_, fresh| (true, fresh)).unwrap());
        assert!(found(6, false, 1).is_some());
    }

    /// C1: made texture views are keyed by record key and texture serial,
    /// never noted in the memo, made over in their own slot for another
    /// texture, and forgotten only for the texture they show.
    #[test]
    fn made_texture_views_are_keyed_by_texture_and_never_in_the_memo() {
        let t = KeyTable::new(64 * 4);
        let found = |key, regions| t.find(key, false, regions, |c, stride| (c, stride));
        let mark = |serial| TextureMark { serial, unordered: false, dimension: 4 };
        let (slot, fresh) = t.put_texture(10, 0, 0, mark(5), |slot, fresh| (true, (slot, fresh))).unwrap();
        assert!(fresh);
        assert_eq!(found(10, 0), Some((Cached::Shown(slot, mark(5)), 0)));
        assert_eq!(t.peek(10, false, 0, |c, _| c), None, "never in the memo");
        assert_eq!(t.find(10, true, 0, |c, _| c), None, "nor in a sampler heap's");
        // The same texture again (put meanwhile): only copied.
        assert_eq!(t.put_texture(10, 0, 0, mark(5), |slot, fresh| (true, (slot, fresh))), Some((slot, false)));
        // The same serial with another shape is another view: made again.
        let other = TextureMark { unordered: true, ..mark(5) };
        assert_eq!(t.put_texture(10, 0, 0, other, |slot, fresh| (true, (slot, fresh))), Some((slot, true)));
        // Another texture (made again): made over, in the entry's own slot.
        assert_eq!(t.put_texture(10, 0, 0, mark(6), |slot, fresh| (true, (slot, fresh))), Some((slot, true)));
        assert_eq!(found(10, 0), Some((Cached::Shown(slot, mark(6)), 0)));
        // Forgotten only for the texture it shows.
        t.forget_texture(10, 0, 5);
        assert!(found(10, 0).is_some());
        t.forget_texture(10, 0, 6);
        assert_eq!(found(10, 0), None);
        // A view that could not be made is not kept, and drops what was there.
        t.put_texture(11, 0, 0, mark(7), |_, _| (true, ())).unwrap();
        t.put_texture(11, 0, 0, mark(8), |_, _| (false, ())).unwrap();
        assert_eq!(found(11, 0), None);
        // A mirror view put for a key held as a texture view (never in the
        // title: a key's plan is fixed) replaces it.
        t.put_texture(12, 0, 0, mark(9), |_, _| (true, ())).unwrap();
        assert!(t.put_view(12, false, 0, 4, |_, fresh| (true, fresh)).unwrap());
        assert!(matches!(found(12, 0), Some((Cached::View(_), 4))));
        // A region leaves: texture views go with the shard's views.
        t.put_texture(13, 0, 0, mark(10), |_, _| (true, ())).unwrap();
        assert_eq!(found(13, 1), None);
        // Slots freed by forgetting are handed out again: a shard never fills from it.
        t.put_texture(100, 1, 0, mark(1), |_, _| (true, ())).unwrap();
        let generation = || t.generations[KeyTable::shard_of(100)].load(std::sync::atomic::Ordering::SeqCst);
        let before = generation();
        for i in 0..10_000u32 {
            let (slot, fresh) = t.put_texture(100, 1, 0, mark(i + 2), |slot, fresh| (true, (slot, fresh))).unwrap();
            assert!(fresh && slot < 64 * 4);
            t.forget_texture(100, 1, i + 2);
        }
        assert_eq!(generation(), before, "the shard never started afresh");
    }

    #[test]
    fn null_kinds_come_back_from_their_codes() {
        let mut all = NullKind::views();
        all.push(NullKind::Sampler);
        for k in all {
            assert_eq!(NullKind::of_code(k.code()), Some(k));
        }
        assert_eq!(NullKind::of_code(0), None);
    }

    /// The memo answers what the shards answered, without their locks, and
    /// only while it holds.
    #[test]
    fn the_memo_holds_what_the_shards_found_while_it_holds() {
        let t = KeyTable::new(64 * 4);
        let peek = |key, sampler, regions| t.peek(key, sampler, regions, |c, stride| (c, stride));
        assert_eq!(peek(6, false, 0), None);
        // A view put: in the memo at once, for its heap kind only.
        let slot = t.put_view(6, false, 0, 12, |slot, _| (true, slot)).unwrap();
        assert_eq!(peek(6, false, 0), Some((Cached::View(slot), 12)));
        assert_eq!(peek(6, true, 0), None);
        // A make that gave no view is not noted; nulls are, with their class.
        t.put_view(7, false, 0, 0, |_, _| (false, ())).unwrap();
        assert_eq!(peek(7, false, 0), None);
        t.put_null(8, false, 0, Cached::Texture(NullKind::TextureSrv(9)), 0);
        t.put_null(9, false, 0, Cached::Null(NullKind::BufferUav), 4);
        assert_eq!(peek(8, false, 0), Some((Cached::Texture(NullKind::TextureSrv(9)), 0)));
        assert_eq!(peek(9, false, 0), Some((Cached::Null(NullKind::BufferUav), 4)));
        // The same key in the other heap kind is another entry.
        t.put_null(6, true, 0, Cached::Null(NullKind::Sampler), 0);
        assert_eq!(peek(6, true, 0), Some((Cached::Null(NullKind::Sampler), 0)));
        assert_eq!(peek(6, false, 0), Some((Cached::View(slot), 12)));
        // An entry pushed out by others of its set is found under the lock, and noted again.
        let set = t.memo_of(6) as *const MemoSet;
        let others: Vec<u64> = (100..).filter(|&k| std::ptr::eq(t.memo_of(k), set)).take(2).collect();
        for &k in &others {
            t.put_null(k, false, 0, Cached::Null(NullKind::Cbv), 0);
        }
        assert_eq!(peek(6, false, 0), None);
        assert_eq!(t.find(6, false, 0, |c, _| c), Some(Cached::View(slot)));
        assert_eq!(peek(6, false, 0), Some((Cached::View(slot), 12)));
        // A region leaves: the view no longer holds, before any shard was
        // looked at with the new epoch; nulls hold.
        assert_eq!(peek(6, false, 1), None);
        assert_eq!(peek(9, false, 1), Some((Cached::Null(NullKind::BufferUav), 4)));
        assert_eq!(t.find(6, false, 1, |c, _| c), None, "the shard dropped it");
        assert_eq!(peek(6, false, 0), None, "its slots were handed out afresh: not even at the old epoch");
        // A view whose mirror place was looked up before the region left is
        // handed over, not kept, and not noted.
        assert!(t.put_view(6, false, 0, 12, |_, fresh| (true, fresh)).unwrap());
        assert_eq!(peek(6, false, 1), None);
        // A writer in the set: nothing is read, nothing is noted.
        let slot = t.put_view(6, false, 1, 12, |slot, _| (true, slot)).unwrap();
        assert_eq!(peek(6, false, 1), Some((Cached::View(slot), 12)));
        let set = t.memo_of(6);
        set.version.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(peek(6, false, 1), None);
        t.put_null(6, false, 1, Cached::Null(NullKind::Cbv), 0);
        set.version.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(peek(6, false, 1), Some((Cached::View(slot), 12)), "the writer that found the set taken left it");
    }

    /// A full shard starts afresh while readers peek: a reader never takes a
    /// slot that was handed to another key for its own (the generation is
    /// read before and after the copy), and the copy the shard's lock
    /// covers is always right.
    #[test]
    fn a_peek_never_takes_a_slot_handed_to_another_key() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        // Two slots a shard: a shard starts afresh at every third key.
        const SLOTS: u32 = KEY_SHARDS as u32 * 2;
        let t = KeyTable::new(SLOTS);
        // The cache's heap: what each slot's descriptor is of (a key).
        let heap: Vec<AtomicU64> = (0..SLOTS).map(|_| AtomicU64::new(0)).collect();
        let stop = AtomicBool::new(false);
        let (sure, redone) = (AtomicU64::new(0), AtomicU64::new(0));
        std::thread::scope(|scope| {
            for w in 0..2u64 {
                let (t, heap, stop) = (&t, &heap, &stop);
                scope.spawn(move || {
                    let mut n = w;
                    while !stop.load(Ordering::Relaxed) {
                        n = n.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        let key = (n >> 40) % 600 + 1;
                        t.put_view(key, false, 0, 0, |slot, fresh| {
                            if fresh {
                                heap[slot as usize].store(key, Ordering::SeqCst);
                            }
                            (true, ())
                        });
                    }
                });
            }
            for r in 0..4u64 {
                let (t, heap, sure, redone) = (&t, &heap, &sure, &redone);
                scope.spawn(move || {
                    let mut n = r + 7;
                    for _ in 0..400_000 {
                        n = n.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        let key = (n >> 40) % 600 + 1;
                        let read = |c: Cached, _| match c {
                            Cached::View(slot) => heap[slot as usize].load(Ordering::SeqCst),
                            _ => 0,
                        };
                        match t.peek(key, false, 0, read) {
                            Some(of) => {
                                assert_eq!(of, key, "a slot of another key was taken for sure");
                                sure.fetch_add(1, Ordering::Relaxed);
                            }
                            None => {
                                if let Some(of) = t.find(key, false, 0, read) {
                                    assert_eq!(of, key, "under the lock");
                                    redone.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                });
            }
            // (The readers end by themselves; then the writers are told.)
            while sure.load(Ordering::Relaxed) + redone.load(Ordering::Relaxed) < 1000 {
                std::thread::yield_now();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            stop.store(true, Ordering::Relaxed);
        });
        assert!(sure.load(Ordering::Relaxed) > 0 && redone.load(Ordering::Relaxed) > 0, "{sure:?} {redone:?}");
    }

    #[test]
    fn a_full_key_shard_starts_afresh() {
        let t = KeyTable::new(KEY_SHARDS as u32 * 2);
        let mut slots = std::collections::HashSet::new();
        for key in 1..2000u64 {
            let slot = t.put_view(key, false, 0, 0, |slot, _| (true, slot)).unwrap();
            assert!(slot < KEY_SHARDS as u32 * 2);
            slots.insert(slot);
            // What is found is what was put for this key, never another's slot.
            assert_eq!(t.find(key, false, 0, |c, _| c), Some(Cached::View(slot)));
            t.put_null(key << 20, false, 0, Cached::Null(NullKind::Cbv), 0);
        }
        assert!(t.shards.iter().all(|s| {
            let s = s.0.lock().unwrap();
            s.views.len() <= 2 && s.nulls.len() <= 2 && s.views.len() + s.free.len() == 2
        }));
        assert!(slots.len() > KEY_SHARDS);
    }

    /// The key maps' hasher: keys that differ in any one bit, and the two
    /// heap kinds, spread over the map's buckets (low bits) and tags (the
    /// top seven), also within one shard of the table (keys whose product's
    /// top six bits are the same).
    #[test]
    fn the_key_hasher_spreads_record_keys() {
        use std::hash::{BuildHasher, BuildHasherDefault};
        let hash = |key: u64, sampler: bool| BuildHasherDefault::<KeyHasher>::default().hash_one((key, sampler));
        let base = hash(0x1234_5678_0000_0042, false);
        for bit in 0..64 {
            let h = hash(0x1234_5678_0000_0042 ^ 1 << bit, false);
            assert!((h ^ base).count_ones() >= 12, "bit {bit}: {:#x}", h ^ base);
        }
        assert_ne!(base, hash(0x1234_5678_0000_0042, true));
        // Record keys as the title's: a small index and a generation.
        let keys: Vec<u64> = (0..40_000u64).map(|i| (i % 7 + 1) << 32 | i).collect();
        let in_shard: Vec<u64> = keys.iter().copied().filter(|k| k.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58 == 5).collect();
        assert!(in_shard.len() > 300, "{}", in_shard.len());
        for set in [&keys, &in_shard] {
            let low: std::collections::HashSet<u64> = set.iter().map(|&k| hash(k, false) & 0x3ff).collect();
            let top: std::collections::HashSet<u64> = set.iter().map(|&k| hash(k, false) >> 57).collect();
            assert!(low.len() as f64 > 0.25 * (set.len().min(1024) as f64), "{} of {}", low.len(), set.len());
            assert!(top.len() >= 112, "{}", top.len());
        }
    }

    #[test]
    fn one_hash_of_all_the_words() {
        let w: [u32; 15] = std::array::from_fn(|i| i as u32 * 7 + 1);
        let h = hash_words(0x1234, &w);
        assert_eq!(h, hash_words(0x1234, &w));
        assert_ne!(h, hash_words(0x1235, &w));
        // Every word counts, the odd last one too.
        for i in 0..15 {
            let mut v = w;
            v[i] ^= 1 << (i % 32);
            assert_ne!(h, hash_words(0x1234, &v), "word {i}");
        }
        // The low bits (the map's buckets) spread for keys that differ high up.
        let low: std::collections::HashSet<u64> = (0..256u32).map(|i| hash_words(0, &[0, i << 24]) & 0xff).collect();
        assert!(low.len() > 64, "{}", low.len());
    }

    #[test]
    fn records_are_cut_by_index_and_a_straddler_has_one_owner() {
        use crate::memory::{PageRun, TileParts};
        let run = |address, tiles| TileParts::whole(&[PageRun { address, tiles }]);
        let record_ranges = |start, step, count, runs: &[Vec<TileParts>]| record_ranges(start, step, count, &runs.concat());
        // A heap that starts 8 bytes into a tile, 32-byte records: record
        // 2047 lies across the first tile boundary (bytes 65,504 + 8 ..).
        let start = 0x10_0000 + 8;
        let count = 10_000;
        // Both tiles dirty, as two runs: one range, the straddler once.
        let both = record_ranges(start, 32, count, &[run(0x10_0000, 1), run(0x11_0000, 1)]);
        assert_eq!(both, vec![(0, 4096)]);
        // Only the second tile: the straddler is in it, from its first byte.
        assert_eq!(record_ranges(start, 32, count, &[run(0x11_0000, 1)]), vec![(2047, 4096)]);
        // Only the first: it ends with the straddler.
        assert_eq!(record_ranges(start, 32, count, &[run(0x10_0000, 1)]), vec![(0, 2048)]);
        // Runs out of order and apart; clipped to the heap and its count.
        let far = record_ranges(start, 32, count, &[run(0x14_0000, 4), run(0x0f_0000, 2), run(0x12_0000, 1)]);
        assert_eq!(far, vec![(0, 2048), (4095, 6144), (8191, 10_000)]);
        // Sampler records step 16.
        assert_eq!(record_ranges(0x20_0000, 16, 2048, &[run(0x20_0000, 1)]), vec![(0, 2048)]);
        assert_eq!(record_ranges(0x20_0004, 16, 8192, &[run(0x21_0000, 1)]), vec![(4095, 8192)]);
        // A run that does not touch the heap.
        assert!(record_ranges(start, 32, count, &[run(0x90_0000, 3)]).is_empty());
    }

    /// Only records with a byte in a dirty 4 KiB part are in the ranges, a
    /// record across a part boundary once, from its first byte.
    #[test]
    fn records_of_dirty_parts_only_and_a_part_straddler_has_one_owner() {
        use crate::memory::TileParts;
        const TILE: u64 = 0x10_0000;
        let part = |mask| [TileParts { address: TILE, mask }];
        // Views (32 bytes) from a tile's start: 128 records a part.
        assert_eq!(record_ranges(TILE, 32, 10_000, &part(1 << 0)), vec![(0, 128)]);
        assert_eq!(record_ranges(TILE, 32, 10_000, &part(1 << 3 | 1 << 4 | 1 << 9)), vec![(384, 640), (1152, 1280)]);
        assert_eq!(record_ranges(TILE, 32, 10_000, &part(u16::MAX)), vec![(0, 2048)]);
        // A heap that starts 8 bytes into the tile: record 127 lies across
        // the boundary of parts 0 and 1 (bytes 4,072 .. 4,104 of the tile).
        let start = TILE + 8;
        assert_eq!(record_ranges(start, 32, 10_000, &part(1 << 0)), vec![(0, 128)], "part 0 ends with the straddler");
        assert_eq!(record_ranges(start, 32, 10_000, &part(1 << 1)), vec![(127, 256)], "part 1 begins with it, from its first byte");
        assert_eq!(record_ranges(start, 32, 10_000, &part(1 << 0 | 1 << 1)), vec![(0, 256)], "both: once");
        // Two parts with one clean part between them: the straddlers at both
        // ends of the clean part are compared, the 126 records inside it not.
        assert_eq!(record_ranges(start, 32, 10_000, &part(1 << 0 | 1 << 2)), vec![(0, 128), (255, 384)]);
        // Parts of two tiles, given in any order; the last part of one tile
        // and the first of the next share their straddler.
        let two = [TileParts { address: TILE + 0x1_0000, mask: 1 }, TileParts { address: TILE, mask: 1 << 15 }];
        assert_eq!(record_ranges(start, 32, 10_000, &two), vec![(1919, 2176)]);
        // Sampler records step 16, a heap 4 bytes in: record 255 straddles.
        assert_eq!(record_ranges(TILE + 4, 16, 2048, &part(1 << 1)), vec![(255, 512)]);
        // Clipped to the heap: a part before its start, a part past its count.
        assert_eq!(record_ranges(TILE + 0x1800, 32, 100, &part(1 << 0)), vec![]);
        assert_eq!(record_ranges(TILE + 0x1800, 32, 10_000, &part(1 << 1 | 1 << 2)), vec![(0, 192)]);
        assert_eq!(record_ranges(TILE + 0x1800, 32, 100, &part(1 << 1 | 1 << 2)), vec![(0, 100)]);
        assert_eq!(record_ranges(TILE, 32, 100, &part(1 << 0 | 1 << 5)), vec![(0, 100)]);
        // Every record with a byte in a dirty part is in exactly one range,
        // and no other record: against a walk of the bytes.
        for (start, step, mask) in [(TILE + 8, 32u64, 0b1010_0110_0000_1001u16), (TILE + 4, 16, 0b0100_0000_0000_0010), (TILE - 40, 32, 0x8001), (TILE + 0xff0, 32, 0x00f0)] {
            let count = 3000u32;
            let dirty = |byte: u64| (TILE..TILE + 0x1_0000).contains(&byte) && mask & 1 << ((byte - TILE) / 4096) != 0;
            let want: Vec<u32> = (0..count).filter(|&i| (0..step).any(|b| dirty(start + u64::from(i) * step + b))).collect();
            let got: Vec<u32> = record_ranges(start, step, count, &part(mask)).iter().flat_map(|&(a, b)| a..b).collect();
            assert_eq!(got, want, "start {start:#x} step {step} mask {mask:#06x}");
        }
        // The parts of a mask, as byte ranges.
        let ranges: Vec<(u64, u64)> = TileParts { address: TILE, mask: 0b1000_0000_0000_0111 }.ranges().collect();
        assert_eq!(ranges, vec![(TILE, TILE + 0x3000), (TILE + 0xf000, TILE + 0x1_0000)]);
        assert_eq!(TileParts { address: TILE, mask: 0 }.ranges().count(), 0);
    }

    /// What a harvest's sync compares after pre-rounds: the parts the
    /// harvest found by itself, and the records pre-rounds left over.
    #[test]
    fn parts_and_ranges_are_taken_apart_and_joined_exactly() {
        use crate::memory::TileParts;
        let p = |address: u64, mask: u16| TileParts { address, mask };
        let parts = [p(0x10000, 0b1011), p(0x20000, 0xffff), p(0x40000, 0b1)];
        assert_eq!(parts_minus(&parts, &[]), parts.to_vec());
        // A tile seen in part, one seen whole (left out), one not in the parts at all.
        let seen = [p(0x10000, 0b0010), p(0x30000, 0b1), p(0x40000, 0b1)];
        assert_eq!(parts_minus(&parts, &seen), vec![p(0x10000, 0b1001), p(0x20000, 0xffff)]);
        // Unions: in order, joined where they touch or overlap.
        assert_eq!(ranges_union(&[(0, 4), (10, 20)], &[]), vec![(0, 4), (10, 20)]);
        assert_eq!(ranges_union(&[(0, 4), (10, 20)], &[(4, 6), (15, 30), (40, 41)]), vec![(0, 6), (10, 30), (40, 41)]);
        assert_eq!(ranges_union(&[], &[(7, 9), (1, 2)]), vec![(1, 2), (7, 9)]);
        // What a round that did `done` leaves: nothing done, all done, pieces
        // out of the middle and over the ends, pieces of other ranges.
        let left = [(0u32, 100u32), (200, 300), (400, 401)];
        assert_eq!(ranges_minus(&left, Vec::new()), left.to_vec());
        assert_eq!(ranges_minus(&left, vec![(200, 300), (0, 100), (400, 401)]), Vec::new());
        assert_eq!(ranges_minus(&left, vec![(250, 260), (10, 20), (0, 5), (90, 210), (500, 600)]), vec![(5, 10), (20, 90), (210, 250), (260, 300), (400, 401)]);
        assert_eq!(ranges_minus(&left, vec![(0, 1000)]), Vec::new());
        // Every record is in exactly one of "done" and "left" (a walk of both).
        let done = vec![(3, 17), (17, 40), (99, 205), (290, 500)];
        let rest = ranges_minus(&left, done.clone());
        for i in 0..600u32 {
            let inside = |r: &[(u32, u32)]| r.iter().any(|&(a, b)| (a..b).contains(&i));
            assert_eq!(inside(&rest), inside(&left) && !inside(&done), "record {i}");
        }
    }

    #[test]
    fn grains_hold_n_records_across_ranges_and_every_record_once() {
        let ranges = [(0u32, 2048u32), (4095, 6144), (8191, 10_000), (20_000, 20_003), (30_000, 30_001)];
        let total: u32 = ranges.iter().map(|&(a, b)| b - a).sum();
        let want: Vec<u32> = ranges.iter().flat_map(|&(a, b)| a..b).collect();
        for n in [1u32, 7, 1000, 2048, 5000, 1 << 20] {
            let g = grains(&ranges, n);
            // Not one job a range, not one a tile: as many as the records need.
            assert_eq!(g.len() as u32, total.div_ceil(n), "n {n}");
            for (i, grain) in g.iter().enumerate() {
                let records: u32 = grain.iter().map(|&(a, b)| b - a).sum();
                assert!(grain.iter().all(|&(a, b)| a < b));
                assert_eq!(records, if i + 1 < g.len() { n } else { total - n * (g.len() as u32 - 1) }, "n {n} grain {i}");
            }
            // Every record once, in order: one owner each.
            let all: Vec<u32> = g.iter().flatten().flat_map(|&(a, b)| a..b).collect();
            assert_eq!(all, want, "n {n}");
        }
        // Many small dirty ranges (one record changed in each of 300 tiles' worth): few jobs.
        let small: Vec<(u32, u32)> = (0..300).map(|i| (i * 2048, i * 2048 + 3)).collect();
        assert_eq!(grains(&small, 2048).len(), 1);
        assert!(grains(&[], 2048).is_empty());
    }

    #[test]
    fn a_small_round_is_made_alone_and_a_large_one_has_jobs_for_every_thread() {
        // Nothing, one dirty part, a handful of API writes: alone, no wake.
        assert!(shape(0, 0, 8, 2048).inline);
        assert!(shape(128, 0, 8, 2048).inline);
        assert!(shape(0, 100, 8, 2048).inline);
        assert!(shape(2048, 50, 8, 2048).inline);
        // A pool with no helpers: always alone.
        assert!(shape(1 << 20, 1 << 16, 1, 2048).inline);
        // The three large syncs of a house frame (some 30 dirty tiles' worth
        // of parts each, 100k records): on every thread, four jobs a thread or more.
        let s = shape(100_000, 0, 8, 2048);
        assert_eq!(s, Shape { inline: false, grain: 2048, slots: 32 });
        assert!(100_000 / s.grain >= 4 * 8);
        // A middling one: smaller grains, so that all eight threads have work.
        let s = shape(16_000, 0, 8, 2048);
        assert_eq!((s.inline, s.grain), (false, 500));
        // Never grains smaller than a part's worth of records, nor larger than asked.
        assert_eq!(shape(4_500, 0, 8, 2048).grain, 141);
        assert_eq!(shape(4_100, 0, 8, 2048).grain, 129);
        assert_eq!(shape(1 << 20, 0, 8, 512).grain, 512);
        assert_eq!(shape(1 << 20, 0, 8, 64).grain, 128);
        // Slot lists (the title-like frame's 34k API writes, a retexture): shared out too.
        let s = shape(0, 1700, 8, 2048);
        assert_eq!((s.inline, s.slots), (false, 54));
        assert_eq!(shape(0, 1 << 20, 8, 2048).slots, 512);
        assert_eq!(shape(0, 300, 8, 2048).slots, 32);
    }

    #[test]
    fn unmirrored_keys_are_known_until_something_becomes_locatable() {
        let k = UnmirroredKeys::new();
        assert_eq!(k.get(7, 3), None);
        k.put(7, 3, NullKind::Cbv, 0);
        k.put(9, 3, NullKind::BufferUav, 12);
        assert_eq!(k.get(7, 3), Some((NullKind::Cbv, 0)));
        assert_eq!(k.get(9, 3), Some((NullKind::BufferUav, 12)));
        // Something became locatable: nothing is known any more.
        assert_eq!(k.get(7, 4), None);
        // A result from before the move, put late (its look-up read epoch 3
        // on another thread while the shard moved on): not kept.
        k.put(7, 4, NullKind::Cbv, 0);
        k.put(7, 3, NullKind::BufferSrv, 0);
        assert_eq!(k.get(7, 4), Some((NullKind::Cbv, 0)));
        assert_eq!(k.get(7, 3), None);
        // A shard starts afresh when it is full, and stays right.
        for key in 0..(4 * UNMIRRORED_SHARDS * UNMIRRORED_PER_SHARD) as u64 {
            k.put(key << 8 | 1, 4, NullKind::BufferSrv, 0);
        }
        assert!(k.shards.iter().all(|s| s.lock().unwrap().keys.len() <= UNMIRRORED_PER_SHARD));
        let last = ((4 * UNMIRRORED_SHARDS * UNMIRRORED_PER_SHARD) as u64 - 1) << 8 | 1;
        assert_eq!(k.get(last, 4), Some((NullKind::BufferSrv, 0)));
    }

    #[test]
    fn walls_of_the_last_second_only() {
        let mut w = Walls::new();
        assert_eq!(w.percentiles(5), (0, 0, 0));
        const S: u64 = 1_000_000_000;
        // An old slow sync, then ten in the last second: 10, 20, .. 100.
        w.push(S / 2, 9_999);
        for i in 1..=10u64 {
            w.push(2 * S + i, 10 * i);
        }
        assert_eq!(w.percentiles(2 * S + 10), (50, 90, 10));
        // Read a little later, with nothing new: those still inside the second (50..=100).
        assert_eq!(w.percentiles(3 * S + 5), (70, 100, 6));
        assert_eq!(w.percentiles(9 * S), (0, 0, 0));
    }
}
