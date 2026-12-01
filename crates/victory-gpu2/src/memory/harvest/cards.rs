//! The card lock in shards (session 2.8i, S; `VICTORY_CARD_SHARDS=N`, 16
//! by default since the PM's decision after run R3; `1`: one lock, as
//! before S).
//! Platform-free; tested natively.
//!
//! The card tiles ([`CardTile`]: "last sent", the undo log, the label, the
//! compare's slot) live in N maps, each behind its own watched lock: tile
//! `t` is in shard `(t / TILE / 16) % N`. What the lock protects is per tile
//! (2.8h review: no rule spans two tiles, no cycle), so a tile's shard is
//! the lock for everything about it. At N = 1 there is one map and one lock,
//! taken and let go where the card lock was before S (a trace test,
//! `the_card_lock_is_taken_where_it_was_before_shards`).
//!
//! **One shard a thread at most.** A thread that holds a shard takes no
//! other: walks let go of one before they take the next ([`Cursor`]), and
//! whole-map work goes shard by shard. Checked always (a thread-local count
//! kept outside the lock, an error log, a debug assert): two shards held
//! by one thread are the only way S could add a lock cycle. The lock order
//! card → physical is unchanged (a shard → physical).
//!
//! **Walk directions.** Step 4 and the labels walk tiles ascending; with
//! shards the landings walk them descending (whole entries and compare
//! sets), so a landing and step 4 do not move through the shards in
//! lockstep. At N = 1 every walk keeps its old direction.

use super::super::held::{At, Held, LockState, Watched};
use super::{CardTile, TILE};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};

/// The card tiles of one shard.
pub(super) type CardMap = HashMap<u64, CardTile>;

/// Shards at most (`VICTORY_CARD_SHARDS` is clamped to it).
pub(super) const MAX: usize = 64;
/// Tiles a group, as a shift: 16 tiles (1 MiB of title memory) go to one
/// shard together.
pub(super) const GROUP_SHIFT: u32 = 4;

/// Shards when `VICTORY_CARD_SHARDS` is unset (the PM, after run R3: S on).
pub(super) const DEFAULT: usize = 16;

/// `VICTORY_CARD_SHARDS`: [`DEFAULT`] when unset or not a number; `0` or
/// `1`: one lock, as before S; at most [`MAX`].
pub(super) fn from_env() -> usize {
    shards_of_setting(std::env::var("VICTORY_CARD_SHARDS").ok().as_deref())
}

fn shards_of_setting(v: Option<&str>) -> usize {
    v.and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(DEFAULT).clamp(1, MAX)
}

/// The group shift: [`GROUP_SHIFT`]; in test builds
/// `VICTORY_CARD_SHARD_SHIFT` may set it (0: a shard a tile, so that every
/// test's few tiles spread over the shards).
fn shift_from_env() -> u32 {
    #[cfg(test)]
    if let Some(v) = std::env::var("VICTORY_CARD_SHARD_SHIFT").ok().and_then(|v| v.parse::<u32>().ok()) {
        return v.min(20);
    }
    GROUP_SHIFT
}

/// One shard on cache lines of its own: a take writes its lock word and
/// its `by` / `since` notes, so two threads taking neighbouring shards
/// would else pass one line back and forth.
#[repr(align(128))]
struct Padded(Watched<CardMap>);

impl std::ops::Deref for Padded {
    type Target = Watched<CardMap>;
    fn deref(&self) -> &Watched<CardMap> {
        &self.0
    }
}

/// The card tiles in shards.
pub(super) struct Cards {
    shards: Box<[Padded]>,
    n: AtomicUsize,
    /// Tiles a group, as a shift ([`GROUP_SHIFT`]; tests may make it 0).
    shift: AtomicU32,
}

std::thread_local! {
    /// The shard map this thread holds a shard of (its address) and how
    /// many shards of it it holds (one at most, outside a bug). Kept outside
    /// the lock: raised before the take, lowered after the release.
    static HOLDS: std::cell::Cell<(usize, u32)> = const { std::cell::Cell::new((0, 0)) };
}

/// A shard taken ([`Cards::shard`]): its map, until it drops.
pub(super) struct Shard<'a> {
    held: std::mem::ManuallyDrop<Held<'a, CardMap>>,
    /// Which shard.
    pub index: usize,
    /// Whether this take is in this thread's count (a take of another
    /// spine's shards while one is held is not: tests that compare two).
    counted: bool,
}

impl std::ops::Deref for Shard<'_> {
    type Target = CardMap;
    fn deref(&self) -> &CardMap {
        &self.held
    }
}

impl std::ops::DerefMut for Shard<'_> {
    fn deref_mut(&mut self) -> &mut CardMap {
        &mut self.held
    }
}

impl Drop for Shard<'_> {
    fn drop(&mut self) {
        // SAFETY: dropped once, here; never used after.
        unsafe { std::mem::ManuallyDrop::drop(&mut self.held) };
        if self.counted {
            let _ = HOLDS.try_with(|h| {
                let (who, k) = h.get();
                h.set((who, k.saturating_sub(1)));
            });
        }
    }
}

/// A second shard taken by a thread that holds one: a bug (a lock cycle is
/// possible). Said loudly, the first few times; a debug assert.
#[cold]
fn two_shards(at: At) {
    static TOLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if TOLD.fetch_add(1, Relaxed) < 8 {
        tracing::error!(at = at.name(), "card lock: A THREAD TAKES A SECOND SHARD WHILE IT HOLDS ONE (one shard a thread at most; two can deadlock): a bug");
    }
    debug_assert!(false, "a thread takes a second card shard at {}", at.name());
}

impl Cards {
    pub(super) fn new(n: usize) -> Cards {
        Cards::with(n, shift_from_env())
    }

    /// `n` shards of `1 << shift` tiles a group.
    pub(super) fn with(n: usize, shift: u32) -> Cards {
        Cards {
            shards: (0..MAX).map(|_| Padded(Watched::new(At::Card, HashMap::new()))).collect(),
            n: AtomicUsize::new(n.clamp(1, MAX)),
            shift: AtomicU32::new(shift),
        }
    }

    /// Shards in use.
    pub(super) fn n(&self) -> usize {
        self.n.load(Relaxed)
    }

    /// The shard of title tile `tile` (an address).
    pub(super) fn of(&self, tile: u64) -> usize {
        let n = self.n();
        if n == 1 { 0 } else { ((tile / TILE) >> self.shift.load(Relaxed)) as usize % n }
    }

    fn me(&self) -> usize {
        self as *const Cards as usize
    }

    /// Takes shard `i` at `at` (waits for it).
    pub(super) fn shard(&self, i: usize, at: At) -> Shard<'_> {
        let me = self.me();
        let counted = HOLDS.with(|h| match h.get() {
            (_, 0) => {
                h.set((me, 1));
                true
            }
            (who, k) if who == me => {
                two_shards(at);
                h.set((me, k + 1));
                true
            }
            _ => false,
        });
        let held = self.shards[i].lock(at);
        Shard { held: std::mem::ManuallyDrop::new(held), index: i, counted }
    }

    /// Takes the shard of title tile `tile`.
    pub(super) fn lock(&self, tile: u64, at: At) -> Shard<'_> {
        self.shard(self.of(tile), at)
    }

    /// Takes shard `i` if it is free now (the watch: it never waits).
    pub(super) fn try_shard(&self, i: usize, at: At) -> Option<Shard<'_>> {
        let me = self.me();
        let (who, k) = HOLDS.with(|h| h.get());
        if k != 0 && who == me {
            // (Held here already: as busy, never a second take.)
            return None;
        }
        let held = self.shards[i].try_lock(at)?;
        let counted = k == 0;
        if counted {
            HOLDS.with(|h| h.set((me, 1)));
        }
        Some(Shard { held: std::mem::ManuallyDrop::new(held), index: i, counted })
    }

    /// A walk that holds one shard at a time.
    pub(super) fn cursor(&self, at: At) -> Cursor<'_> {
        Cursor { cards: self, at, held: None, visits: 0, takes: 0 }
    }

    /// Whether this thread holds a shard of these.
    pub(super) fn held_by_me(&self) -> bool {
        let me = self.me();
        HOLDS.try_with(|h| matches!(h.get(), (who, k) if who == me && k != 0)).unwrap_or(false)
    }

    /// The shards that tiles `[first, last)` (tile numbers) are in, each
    /// once, in the order the range meets them.
    pub(super) fn shards_of(&self, first: u64, last: u64) -> Vec<usize> {
        let n = self.n();
        if n == 1 {
            return vec![0];
        }
        if last <= first {
            return Vec::new();
        }
        let shift = self.shift.load(Relaxed);
        let (g0, g1) = (first >> shift, (last - 1) >> shift);
        if g1 - g0 + 1 >= n as u64 {
            return (0..n).collect();
        }
        (g0..=g1).map(|g| g as usize % n).collect()
    }

    /// Tile numbers of `[first, last)` in shard `i`, ascending.
    pub(super) fn tiles_in(&self, i: usize, first: u64, last: u64) -> impl Iterator<Item = u64> + '_ {
        let n = self.n() as u64;
        let shift = self.shift.load(Relaxed);
        let (g0, g1) = (first >> shift, last.saturating_sub(1) >> shift);
        // The first group of shard i at or after g0.
        let start = if n == 1 { g0 } else { g0 + (i as u64 + n - g0 % n) % n };
        let step = n.max(1);
        (0..).map(move |k| start + k * step).take_while(move |&g| g <= g1 && last > first).flat_map(move |g| {
            let (a, b) = ((g << shift).max(first), ((g + 1) << shift).min(last));
            a..b
        })
    }

    /// How many tiles of `[first, last)` are in shard `i`.
    pub(super) fn count_in(&self, i: usize, first: u64, last: u64) -> u64 {
        if self.n() == 1 {
            return last.saturating_sub(first);
        }
        self.tiles_in(i, first, last).count() as u64
    }

    /// Runs `f` on each of `tiles` (addresses) under its shard: one take a
    /// shard, the tiles of a shard in their order. At one shard: one take,
    /// whatever `tiles` holds.
    pub(super) fn each(&self, tiles: &[u64], at: At, mut f: impl FnMut(&mut CardMap, u64)) {
        let n = self.n();
        if n == 1 {
            let mut c = self.shard(0, at);
            for &t in tiles {
                f(&mut c, t);
            }
            return;
        }
        let mut by: Vec<Vec<u64>> = vec![Vec::new(); n];
        for &t in tiles {
            by[self.of(t)].push(t);
        }
        for (i, ts) in by.iter().enumerate() {
            if ts.is_empty() {
                continue;
            }
            let mut c = self.shard(i, at);
            for &t in ts {
                f(&mut c, t);
            }
        }
    }

    /// Card tiles, shard by shard (each taken in turn).
    pub(super) fn len(&self, at: At) -> usize {
        (0..self.n()).map(|i| self.shard(i, at).len()).sum()
    }

    /// Card tiles if every shard is free now (the watch's gauge).
    pub(super) fn len_now(&self, at: At) -> Option<usize> {
        let mut n = 0;
        for i in 0..self.n() {
            n += self.try_shard(i, at)?.len();
        }
        Some(n)
    }

    /// The longest-held shard as the card lock's state (the watch; no lock
    /// taken): its holder, and the waiters of every shard. Free: none held.
    pub(super) fn state(&self) -> LockState {
        let mut out = LockState { what: At::Card, held: None, waiting: 0 };
        for w in &self.shards[..self.n()] {
            let s = w.state();
            out.waiting += s.waiting;
            if let Some(h) = s.held
                && out.held.is_none_or(|o| h.2 > o.2)
            {
                out.held = Some(h);
            }
        }
        out
    }

    /// [`state`](Self::state) in words, naming the shard when there are several.
    pub(super) fn shown(&self) -> String {
        let n = self.n();
        if n == 1 {
            return self.state().shown();
        }
        let longest = (0..n).filter_map(|i| self.shards[i].state().held.map(|h| (i, h.2))).max_by_key(|&(_, ms)| ms);
        match longest {
            Some((i, _)) => format!("{} (longest-held of {n} shards: shard {i})", self.state().shown()),
            None => format!("{} ({n} shards)", self.state().shown()),
        }
    }

    /// Whether one taker has held a shard for over `ms`.
    pub(super) fn held_over(&self, ms: u64) -> bool {
        self.shards[..self.n()].iter().any(|w| w.held_over(ms))
    }

    /// Puts the tiles in `n` shards of `1 << shift` tiles a group (tests;
    /// nothing may use the map meanwhile).
    #[cfg(test)]
    pub(super) fn reshard(&self, n: usize, shift: u32) {
        let mut all = Vec::new();
        for i in 0..self.n() {
            all.extend(self.shard(i, At::Test).drain());
        }
        self.n.store(n.clamp(1, MAX), Relaxed);
        self.shift.store(shift, Relaxed);
        for (t, ct) in all {
            self.lock(t, At::Test).insert(t, ct);
        }
    }
}

/// A walk over tiles that holds one shard at a time ([`Cards::cursor`]): it
/// lets go of the shard it holds before it takes the next, and keeps it
/// while the walk stays in it, across ranges too, until
/// [`release`](Self::release) or the drop. At one shard: one take until let go.
pub(super) struct Cursor<'a> {
    cards: &'a Cards,
    at: At,
    held: Option<Shard<'a>>,
    /// Tiles visited under the shard held now.
    visits: u32,
    /// Takes made.
    pub takes: u64,
}

impl Cursor<'_> {
    /// The map that holds title tile `tile`: its shard, taken if it is not
    /// the one held (that one let go first).
    pub(super) fn tile(&mut self, tile: u64) -> &mut CardMap {
        self.visit(tile).0
    }

    /// [`tile`](Self::tile), and how many tiles were visited under this
    /// take, this one included.
    pub(super) fn visit(&mut self, tile: u64) -> (&mut CardMap, u32) {
        let i = self.cards.of(tile);
        if self.held.as_ref().is_none_or(|h| h.index != i) {
            // Let go first: one shard a thread.
            self.held = None;
            self.held = Some(self.cards.shard(i, self.at));
            self.visits = 0;
            self.takes += 1;
        }
        self.visits += 1;
        let v = self.visits;
        (self.held.as_mut().expect("taken above"), v)
    }

    /// Lets go of the shard held (the next visit takes one again).
    pub(super) fn release(&mut self) {
        self.held = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixteen_shards_unless_the_setting_says_otherwise() {
        assert_eq!(shards_of_setting(None), 16);
        assert_eq!(shards_of_setting(Some("x")), 16);
        assert_eq!((shards_of_setting(Some("0")), shards_of_setting(Some("1"))), (1, 1));
        assert_eq!((shards_of_setting(Some("4")), shards_of_setting(Some("200"))), (4, MAX));
    }

    #[test]
    fn tiles_go_to_shards_by_groups_of_sixteen_and_a_range_names_each_shard_once() {
        let c = Cards::with(4, GROUP_SHIFT);
        let t = |k: u64| k * TILE;
        assert_eq!((c.of(t(0)), c.of(t(15)), c.of(t(16)), c.of(t(63)), c.of(t(64))), (0, 0, 1, 3, 0));
        assert_eq!(c.shards_of(0, 1), vec![0]);
        assert_eq!(c.shards_of(10, 40), vec![0, 1, 2]);
        assert_eq!(c.shards_of(10, 200), vec![0, 1, 2, 3]);
        assert_eq!(c.shards_of(5, 5), Vec::<usize>::new());
        // Each tile of a range in exactly one shard's list.
        for (first, last) in [(0u64, 1u64), (3, 70), (17, 18), (100, 333), (64, 128)] {
            let mut all: Vec<u64> = c.shards_of(first, last).into_iter().flat_map(|i| c.tiles_in(i, first, last).collect::<Vec<_>>()).collect();
            all.sort_unstable();
            assert_eq!(all, (first..last).collect::<Vec<_>>(), "[{first}, {last})");
            for i in 0..4 {
                assert!(c.tiles_in(i, first, last).all(|k| c.of(t(k)) == i));
                assert_eq!(c.count_in(i, first, last), c.tiles_in(i, first, last).count() as u64);
            }
        }
        let one = Cards::with(1, GROUP_SHIFT);
        assert_eq!(one.shards_of(0, 1000), vec![0]);
        assert_eq!(one.tiles_in(0, 7, 12).collect::<Vec<_>>(), vec![7, 8, 9, 10, 11]);
    }

    #[test]
    fn a_cursor_holds_one_shard_at_a_time_and_counts_it() {
        use super::super::super::held::{trace_begin, trace_end};
        let c = Cards::with(4, GROUP_SHIFT);
        assert!(!c.held_by_me());
        trace_begin();
        let mut cur = c.cursor(At::Test);
        for k in [0u64, 1, 15, 16, 17, 40] {
            cur.tile(k * TILE).insert(k * TILE, CardTile::default());
            assert!(c.held_by_me());
        }
        assert_eq!(cur.takes, 3);
        cur.release();
        assert!(!c.held_by_me());
        let t = trace_end();
        let mut held = 0i32;
        for x in &t {
            held += if x.2 { 1 } else { -1 };
            assert!((0..=1).contains(&held), "two shards at once: {t:?}");
        }
        assert_eq!(t.len(), 6);
        assert_eq!(c.len(At::Test), 6);
        assert_eq!(c.len_now(At::Test), Some(6));
        let g = c.shard(1, At::Test);
        assert!(c.try_shard(2, At::Test).is_none(), "a thread holding a shard takes no other, even to look");
        drop(g);
        assert!(!c.held_by_me());
    }

    #[test]
    #[cfg(debug_assertions)]
    fn a_second_shard_taken_by_one_thread_is_caught() {
        let c = Cards::with(4, GROUP_SHIFT);
        let r = std::thread::spawn(move || {
            let _a = c.shard(0, At::Test);
            let _b = c.shard(1, At::Test);
        })
        .join();
        assert!(r.is_err(), "the debug assert fires");
    }
}
