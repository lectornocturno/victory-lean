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
pub(crate) struct KeyTable {
    shards: Vec<std::sync::Mutex<KeyShard>>,
}

struct KeyShard {
    /// (Record key, sampler heap) → (slot of the cache's heap, strides word).
    views: std::collections::HashMap<(u64, bool), (u32, u32)>,
    /// (Record key, sampler heap) → (null or texture null, strides word):
    /// these do not depend on the mirror, and outlive region changes.
    nulls: std::collections::HashMap<(u64, bool), (Cached, u32)>,
    free: Vec<u32>,
    all: std::ops::Range<u32>,
    /// The regions epoch (`memory::REGIONS_EPOCH`) the views were made at.
    epoch: u64,
}

const KEY_SHARDS: usize = 64;

impl KeyTable {
    /// A table over `slots` descriptor slots of the cache's own heap.
    pub(crate) fn new(slots: u32) -> KeyTable {
        let per = slots / KEY_SHARDS as u32;
        KeyTable {
            shards: (0..KEY_SHARDS as u32)
                .map(|s| {
                    std::sync::Mutex::new(KeyShard {
                        views: Default::default(),
                        nulls: Default::default(),
                        free: (s * per..(s + 1) * per).rev().collect(),
                        all: s * per..(s + 1) * per,
                        epoch: 0,
                    })
                })
                .collect(),
        }
    }

    /// The shard of `key`, its views dropped if a region left since they
    /// were made (`regions`: the regions epoch now).
    fn shard(&self, key: u64, regions: u64) -> std::sync::MutexGuard<'_, KeyShard> {
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut s = self.shards[(h >> 58) as usize % KEY_SHARDS].lock().unwrap_or_else(|e| e.into_inner());
        if s.epoch < regions {
            s.epoch = regions;
            s.views.clear();
            s.free = s.all.clone().rev().collect();
        }
        s
    }

    /// What is cached for `key` in a heap of this kind, handed to `copy`
    /// (with its strides word) while the shard's lock is held.
    pub(crate) fn find<R>(&self, key: u64, sampler: bool, regions: u64, copy: impl FnOnce(Cached, u32) -> R) -> Option<R> {
        let s = self.shard(key, regions);
        if let Some(&(slot, stride)) = s.views.get(&(key, sampler)) {
            return Some(copy(Cached::View(slot), stride));
        }
        let &(cached, stride) = s.nulls.get(&(key, sampler))?;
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
        let mut s = self.shard(key, regions);
        if let Some(&(slot, _)) = s.views.get(&(key, sampler)) {
            return Some(make(slot, false).1);
        }
        if s.free.is_empty() {
            // Full: the shard starts afresh (slots that copied from it hold
            // their own descriptors).
            s.views.clear();
            s.free = s.all.clone().rev().collect();
        }
        let slot = s.free.pop()?;
        let (keep, r) = make(slot, true);
        // (A shard that moved on to a later epoch: the view was made of a
        // mirror place looked up before a region left.)
        if keep && s.epoch == regions {
            s.views.insert((key, sampler), (slot, stride));
        } else {
            s.free.push(slot);
        }
        Some(r)
    }

    /// `key` makes no view in a heap of this kind, whatever the mirror holds.
    pub(crate) fn put_null(&self, key: u64, sampler: bool, regions: u64, cached: Cached, stride: u32) {
        debug_assert!(!matches!(cached, Cached::View(_)));
        let mut s = self.shard(key, regions);
        if s.nulls.len() >= s.all.len().max(1) {
            s.nulls.clear();
        }
        s.nulls.insert((key, sampler), (cached, stride));
    }
}

/// The records of a heap (`count` of them, `step` bytes each, the first at
/// `start`) with a byte in any of the dirty `runs`: record index ranges
/// `[first, end)`, in order, disjoint and not touching. Cut **by record
/// index**: a record across a tile or page boundary is in exactly one range
/// and is read from its first byte, wherever the heap starts.
pub(crate) fn record_ranges(start: u64, step: u64, count: u32, runs: &[crate::memory::PageRun]) -> Vec<(u32, u32)> {
    let end = start + step * u64::from(count);
    let mut out: Vec<(u32, u32)> = Vec::new();
    for r in runs {
        let (a, b) = (r.address.max(start), (r.address.saturating_add(u64::from(r.tiles) * crate::memory::TILE)).min(end));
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
            let s = s.lock().unwrap();
            s.views.len() <= 2 && s.nulls.len() <= 2 && s.views.len() + s.free.len() == 2
        }));
        assert!(slots.len() > KEY_SHARDS);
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
        use crate::memory::PageRun;
        let run = |address, tiles| PageRun { address, tiles };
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
