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
