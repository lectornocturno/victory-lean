//! The read scope (`VICTORY_SCOPE`): a harvest looks only at the title memory
//! the submissions it serves can read, not at everything bound.
//!
//! At translation each piece records the title memory it names
//! ([`Reads`]): everything through `Recorder::mirror` (root views, vertex and
//! index views, indirect arguments), the buffer and constant views at its
//! programs' table entries, copy sources. A piece is **wide** when what it
//! reads cannot be named: a program that picks buffer views from the heap by
//! a computed index (the strides table, `SLOT_STRIDES`), reads title memory by
//! address, or picks a table view by a root constant.
//!
//! Each ask for a harvest brings what it serves ([`Ask`]); the harvest takes
//! the union of the asks since the last one began ([`Acc`]) and turns it into
//! a [`Want`]: all bound memory, or the named ranges plus what the
//! subscribers always need (the descriptor heaps; tracked texture memory is
//! always looked at). Write watch, the view guards and memory write watching
//! cannot see are asked only inside it; a page outside stays dirty (its
//! kernel bit, or its unguarded page) until a harvest wants it.
//!
//! **Wide submissions.** By default (`wide-all`) every harvest that serves a
//! wide piece looks at all bound memory; only harvests whose pieces can all be
//! named, and those that serve no reader (behind a batch that wrote, carried
//! ranges), are scoped. `heap` is the old core's rule (`victory-gpu`
//! `draw.rs` `heap_buffers`): a wide piece's named ranges at every harvest,
//! everything once a frame (or 100 ms). It hung the card in the title's
//! compute chain (`list/translate/host/draw.rs` `HANG_CHAIN`) at the house's
//! load (run `sc4-pic-heap`, digest 61): the old core read loose memory live,
//! here it is a copy, so memory a frame late is late for the chain too.
//! `all`: every harvest looks at everything (the path before).
//!
//! Staleness is per address: a view page taken for one address goes up at
//! every bound address that shows it (as before), so no address of a taken
//! page is left behind.

use std::sync::{Arc, OnceLock};

use super::TILE;
use super::directory::Directory;

/// The setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Every harvest looks at everything bound (the path before the scope).
    All,
    /// Named ranges at every harvest; everything once a frame when a wide
    /// piece is served (hung the card: see the module text).
    Heap,
    /// Named ranges, and everything at every harvest that serves a wide piece
    /// (the default).
    WideAll,
}

impl Mode {
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            Some("all" | "0" | "off") => Mode::All,
            Some("heap") => Mode::Heap,
            _ => Mode::WideAll,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::All => "all",
            Mode::Heap => "heap",
            Mode::WideAll => "wide-all",
        }
    }
}

/// `VICTORY_SCOPE` (`wide-all` by default; `all`: the path before; `heap`), read once.
pub fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let m = Mode::parse(std::env::var("VICTORY_SCOPE").ok().as_deref());
        tracing::warn!(
            target: "memory",
            "memory: VICTORY_SCOPE={}: {}",
            m.name(),
            match m {
                Mode::All => "every harvest looks at everything bound",
                Mode::WideAll => "a harvest looks only at what its submissions name, everything when one holds a wide piece",
                Mode::Heap => "a harvest looks only at what its submissions name, wide ones everything once a frame (hung the card at the house's load)",
            }
        );
        m
    })
}

/// Whether translation records what pieces read.
pub fn recording() -> bool {
    mode() != Mode::All
}

/// What one piece names, merged and in address order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    pub ranges: Vec<(u64, u64)>,
    pub wide: bool,
}

impl Reads {
    pub fn new(ranges: Vec<(u64, u64)>, wide: bool) -> Reads {
        Reads { ranges: merged(ranges), wide }
    }
}

/// Overlapping or touching ranges merged, in address order; empty ones gone.
pub fn merged(mut r: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    r.retain(|&(_, len)| len != 0);
    r.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(r.len());
    for (a, len) in r {
        let end = a.saturating_add(len);
        match out.last_mut() {
            Some(last) if a <= last.0 + last.1 => last.1 = (last.0 + last.1).max(end) - last.0,
            _ => out.push((a, end - a)),
        }
    }
    out
}

/// What an ask for a harvest brings to the harvest it waits for.
#[derive(Clone, Debug)]
pub enum Ask {
    /// Everything bound (callers that do not say).
    All,
    /// Nothing read (a harvest asked to read results back).
    Nothing,
    /// The pieces it serves.
    Reads(Vec<Arc<Reads>>),
}

/// The asks since the last harvest began.
#[derive(Default)]
pub(crate) struct Acc {
    all: bool,
    wide: bool,
    reads: Vec<Arc<Reads>>,
    asks: u64,
}

impl Acc {
    pub fn add(&mut self, ask: Ask) {
        self.asks += 1;
        match ask {
            Ask::All => self.all = true,
            Ask::Nothing => {}
            Ask::Reads(r) => {
                for x in r {
                    self.wide |= x.wide;
                    if !x.ranges.is_empty() || x.wide {
                        self.reads.push(x);
                    }
                }
            }
        }
    }
}

/// A wide piece's memory is at most this late where frames stall (a loading screen with no frame
/// waits): the full pass also comes when this long has gone since the last one (review).
pub(crate) const ALL_EVERY_MS: u64 = 100;

/// Which frame last had a harvest that looked at everything, and when (ms on the caller's clock).
pub(crate) struct Rule {
    last_all: u64,
    last_all_ms: u64,
}

impl Default for Rule {
    fn default() -> Rule {
        Rule { last_all: u64::MAX, last_all_ms: 0 }
    }
}

impl Rule {
    /// Whether a harvest begun in `frame` at `now_ms` serving `acc` looks at everything.
    pub fn all(&mut self, mode: Mode, acc: &Acc, frame: u64, now_ms: u64) -> bool {
        let all = match mode {
            Mode::All => true,
            _ if acc.all => true,
            Mode::WideAll => acc.wide,
            Mode::Heap => acc.wide && (self.last_all != frame || now_ms.saturating_sub(self.last_all_ms) >= ALL_EVERY_MS),
        };
        if all {
            self.last_all = frame;
            self.last_all_ms = now_ms;
        }
        all
    }
}

/// Milliseconds since the first call (the rule's clock).
fn now_ms() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// What a harvest looks at.
#[derive(Debug, Default)]
pub(crate) enum Want {
    #[default]
    All,
    Tiles(Tiles),
}

/// Mirror tiles wanted, as bits by mirror tile, and the title ranges they
/// came from (merged).
#[derive(Debug, Default)]
pub(crate) struct Tiles {
    bits: Vec<u64>,
    pub ranges: Vec<(u64, u64)>,
    /// Mirror tiles set.
    pub count: u64,
}

impl Tiles {
    /// The mirror tiles that hold a byte of `ranges` (title addresses).
    pub fn of(dir: &Directory, ranges: Vec<(u64, u64)>) -> Tiles {
        let ranges = merged(ranges);
        let n = dir.capacity().div_ceil(TILE).div_ceil(64) as usize;
        let mut t = Tiles { bits: vec![0; n], ranges: Vec::new(), count: 0 };
        for &(a, len) in &ranges {
            let mut at = a / TILE * TILE;
            let end = a.saturating_add(len);
            while at < end {
                if let Some(m) = dir.mirror_of(at) {
                    t.set(m / TILE);
                }
                at += TILE;
            }
        }
        t.ranges = ranges;
        t
    }

    fn set(&mut self, mirror_tile: u64) {
        if let Some(w) = self.bits.get_mut((mirror_tile / 64) as usize) {
            let bit = 1 << (mirror_tile % 64);
            if *w & bit == 0 {
                *w |= bit;
                self.count += 1;
            }
        }
    }

    pub fn has(&self, mirror_tile: u64) -> bool {
        self.bits.get((mirror_tile / 64) as usize).is_some_and(|w| w & (1 << (mirror_tile % 64)) != 0)
    }
}

impl Want {
    /// The want of a harvest serving `acc` (`all`: [`Rule::all`]'s answer),
    /// with `always` (the subscribers' memory) added to a scoped one.
    pub fn of(dir: &Directory, acc: Acc, all: bool, always: Vec<(u64, u64)>) -> Want {
        if all {
            return Want::All;
        }
        let mut ranges = always;
        for r in &acc.reads {
            ranges.extend_from_slice(&r.ranges);
        }
        Want::Tiles(Tiles::of(dir, ranges))
    }

    pub fn is_all(&self) -> bool {
        matches!(self, Want::All)
    }

    /// Whether mirror tile `mirror_tile` is wanted (tracked tiles always are:
    /// the texture subscriber's).
    pub fn mirror_tile(&self, dir: &Directory, mirror_tile: u64) -> bool {
        match self {
            Want::All => true,
            Want::Tiles(t) => t.has(mirror_tile) || dir.is_tracked(mirror_tile),
        }
    }

    /// [`mirror_tile`](Self::mirror_tile) for mirror tiles `[64 w, 64 w + 64)`, a word.
    pub fn mirror_word(&self, dir: &Directory, w: usize) -> u64 {
        match self {
            Want::All => u64::MAX,
            Want::Tiles(t) => t.bits.get(w).copied().unwrap_or(0) | dir.tracked_word(w),
        }
    }

    /// Whether the tile at title address `at` is wanted.
    pub fn title(&self, dir: &Directory, at: u64) -> bool {
        match self {
            Want::All => true,
            Want::Tiles(_) => dir.mirror_of(at).is_some_and(|m| self.mirror_tile(dir, m / TILE)),
        }
    }
}

/// The worker begins a harvest serving `acc` in `frame`: its want (counted on the budget line:
/// `scope_all_harvests`, `scope_harvests`, `scope_mb`, `scope_wide_harvests`).
pub(crate) fn begin(rule: &mut Rule, dir: &Directory, acc: Acc, frame: u64, always: impl FnOnce() -> Vec<(u64, u64)>) -> Want {
    use crate::budget::{Counter, add};
    let mode = mode();
    let all = rule.all(mode, &acc, frame, now_ms());
    if mode != Mode::All {
        add(Counter::ScopeWideHarvests, u64::from(acc.wide));
        add(if all { Counter::ScopeAllHarvests } else { Counter::ScopeHarvests }, 1);
    }
    let always = if all { Vec::new() } else { always() };
    add(Counter::ScopeAlwaysBytes, always.iter().map(|r| r.1).sum());
    let want = Want::of(dir, acc, all, always);
    if let Want::Tiles(t) = &want {
        add(Counter::ScopeBytes, t.count * TILE);
    }
    want
}

/// The longest harvest of each frame (the harvest worker's wall, as `harvest_busy_ms`): with the
/// scope, the once-a-frame full pass sends what scoped harvests left, so one harvest a frame may be
/// long while the total falls. Each frame's longest goes to `harvest_longest_ms` on the budget line
/// (summed: the line shows its mean a frame), and to a histogram whose percentiles a `memory:
/// longest pass` line gives every 10 s, over the whole run and since 120 s after the first harvest.
pub(crate) struct Longest {
    frame: u64,
    max_ns: u64,
    all: Hist,
    settled: Hist,
    started: Option<std::time::Instant>,
    said: Option<std::time::Instant>,
}

/// Frames by their longest pass, in 0.1 ms buckets up to 2 s (the last bucket holds the rest).
pub(crate) struct Hist {
    buckets: Vec<u32>,
    n: u64,
    max_ns: u64,
}

const BUCKET_NS: u64 = 100_000;
const BUCKETS: usize = 20_000;

impl Default for Hist {
    fn default() -> Hist {
        Hist { buckets: vec![0; BUCKETS], n: 0, max_ns: 0 }
    }
}

impl Hist {
    pub fn add(&mut self, ns: u64) {
        self.buckets[((ns / BUCKET_NS) as usize).min(BUCKETS - 1)] += 1;
        self.n += 1;
        self.max_ns = self.max_ns.max(ns);
    }

    /// The `q`-quantile (0..=1), as the upper edge of its bucket, in ms (0 with nothing added).
    pub fn quantile_ms(&self, q: f64) -> f64 {
        if self.n == 0 {
            return 0.0;
        }
        let want = ((q * self.n as f64).ceil() as u64).clamp(1, self.n);
        let mut seen = 0u64;
        for (i, &c) in self.buckets.iter().enumerate() {
            seen += u64::from(c);
            if seen >= want {
                return ((i as u64 + 1) * BUCKET_NS) as f64 / 1e6;
            }
        }
        self.max_ns as f64 / 1e6
    }

    fn said(&self) -> String {
        format!("frames {} p50 {:.1} p90 {:.1} p99 {:.1} max {:.1}", self.n, self.quantile_ms(0.5), self.quantile_ms(0.9), self.quantile_ms(0.99), self.max_ns as f64 / 1e6)
    }
}

impl Longest {
    fn new() -> Longest {
        Longest { frame: 0, max_ns: 0, all: Hist::default(), settled: Hist::default(), started: None, said: None }
    }

    /// A harvest of `ns` ended in `frame` (`settled`: past the first 120 s). Whether a frame closed.
    pub fn pass(&mut self, ns: u64, frame: u64, settled: bool) -> Option<u64> {
        let mut closed = None;
        if frame != self.frame {
            if self.max_ns != 0 {
                self.all.add(self.max_ns);
                if settled {
                    self.settled.add(self.max_ns);
                }
                closed = Some(self.max_ns);
            }
            self.frame = frame;
            self.max_ns = 0;
        }
        self.max_ns = self.max_ns.max(ns);
        closed
    }
}

/// The harvest worker ended a harvest of `ns` nanoseconds ([`Longest`]).
pub(crate) fn pass_done(ns: u64) {
    static L: std::sync::Mutex<Option<Longest>> = std::sync::Mutex::new(None);
    let mut g = L.lock().unwrap_or_else(|e| e.into_inner());
    let l = g.get_or_insert_with(Longest::new);
    let now = std::time::Instant::now();
    let started = *l.started.get_or_insert(now);
    let settled = now.duration_since(started).as_secs() >= 120;
    if let Some(longest) = l.pass(ns, crate::frame::current(), settled) {
        crate::budget::add(crate::budget::Counter::HarvestLongestNs, longest);
    }
    if l.said.is_none_or(|s| now.duration_since(s).as_secs() >= 10) {
        l.said = Some(now);
        tracing::info!(target: "memory", "memory: longest pass a frame (ms): whole run {} | since 120 s {} | scope {}", l.all.said(), l.settled.said(), mode().name());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::directory::RegionKind;

    fn reads(r: &[(u64, u64)], wide: bool) -> Ask {
        Ask::Reads(vec![Arc::new(Reads::new(r.to_vec(), wide))])
    }

    #[test]
    fn ranges_merge_touching_and_overlapping() {
        assert_eq!(merged(vec![(10, 5), (0, 10), (30, 0), (14, 6), (40, 1)]), vec![(0, 20), (40, 1)]);
    }

    #[test]
    fn the_setting_is_wide_all_unless_it_says_all_or_heap() {
        assert_eq!(Mode::parse(None), Mode::WideAll);
        assert_eq!(Mode::parse(Some("all")), Mode::All);
        assert_eq!(Mode::parse(Some("0")), Mode::All);
        assert_eq!(Mode::parse(Some("heap")), Mode::Heap);
        assert_eq!(Mode::parse(Some("wide-all")), Mode::WideAll);
        assert_eq!(Mode::parse(Some("junk")), Mode::WideAll);
    }

    #[test]
    fn all_mode_looks_at_everything_always() {
        let mut r = Rule::default();
        let mut acc = Acc::default();
        acc.add(reads(&[(0x1000, 4)], false));
        assert!(r.all(Mode::All, &acc, 1, 0));
        assert!(r.all(Mode::All, &Acc::default(), 1, 0));
    }

    #[test]
    fn a_wide_piece_brings_everything_once_a_frame() {
        let mut r = Rule::default();
        let mut wide = Acc::default();
        wide.add(reads(&[(0x1000, 4)], true));
        let mut narrow = Acc::default();
        narrow.add(reads(&[(0x1000, 4)], false));
        assert!(!r.all(Mode::Heap, &narrow, 5, 0));
        assert!(r.all(Mode::Heap, &wide, 5, 0), "the frame's first wide harvest");
        assert!(!r.all(Mode::Heap, &wide, 5, 0), "once a frame");
        assert!(r.all(Mode::Heap, &wide, 6, 0), "the next frame again");
        assert!(r.all(Mode::WideAll, &wide, 6, 0), "the fallback: every time");
        assert!(!r.all(Mode::WideAll, &narrow, 6, 0));
    }

    #[test]
    fn an_ask_that_does_not_say_brings_everything() {
        let mut r = Rule::default();
        let mut acc = Acc::default();
        acc.add(Ask::Nothing);
        assert!(!r.all(Mode::Heap, &acc, 1, 0));
        acc.add(Ask::All);
        assert!(r.all(Mode::Heap, &acc, 1, 0));
    }

    #[test]
    fn where_frames_stall_the_full_pass_comes_by_time() {
        let mut r = Rule::default();
        let mut wide = Acc::default();
        wide.add(reads(&[], true));
        assert!(r.all(Mode::Heap, &wide, 9, 1000));
        assert!(!r.all(Mode::Heap, &wide, 9, 1000 + ALL_EVERY_MS - 1));
        assert!(r.all(Mode::Heap, &wide, 9, 1000 + ALL_EVERY_MS), "same frame, but long enough");
        assert!(!r.all(Mode::Heap, &wide, 9, 1000 + ALL_EVERY_MS + 1));
    }

    #[test]
    fn a_harvest_that_looked_at_everything_counts_as_the_frames_pass() {
        let mut r = Rule::default();
        let mut all = Acc::default();
        all.add(Ask::All);
        assert!(r.all(Mode::Heap, &all, 7, 0));
        let mut wide = Acc::default();
        wide.add(reads(&[], true));
        assert!(!r.all(Mode::Heap, &wide, 7, 0));
    }

    #[test]
    fn the_want_holds_the_tiles_of_named_ranges_and_always_ranges() {
        let dir = Directory::new(1 << 30);
        dir.add(0x1000_0000, 16 * TILE, RegionKind::Watched).unwrap();
        let mut acc = Acc::default();
        // Two bytes across a tile edge, and one tile in the middle.
        acc.add(reads(&[(0x1000_0000 + TILE - 1, 2), (0x1000_0000 + 5 * TILE + 8, 8)], false));
        let w = Want::of(&dir, acc, false, vec![(0x1000_0000 + 9 * TILE, 1)]);
        let wanted: Vec<u64> = (0..16).filter(|k| w.title(&dir, 0x1000_0000 + k * TILE)).collect();
        assert_eq!(wanted, vec![0, 1, 5, 9]);
        assert!(!w.title(&dir, 0x2000_0000), "memory no region holds is not wanted");
        assert!(Want::of(&dir, Acc::default(), true, Vec::new()).title(&dir, 0x1000_0000 + 3 * TILE));
    }

    #[test]
    fn tracked_tiles_are_always_wanted() {
        let dir = Directory::new(1 << 30);
        dir.add(0x1000_0000, 4 * TILE, RegionKind::Watched).unwrap();
        let w = Want::of(&dir, Acc::default(), false, Vec::new());
        let m = dir.mirror_of(0x1000_0000 + 2 * TILE).unwrap() / TILE;
        assert!(!w.title(&dir, 0x1000_0000 + 2 * TILE));
        dir.set_tracked(m, true);
        assert!(w.title(&dir, 0x1000_0000 + 2 * TILE));
    }

    #[test]
    fn a_frames_longest_pass_is_counted_once_it_closes() {
        let mut l = Longest::new();
        assert_eq!(l.pass(5, 1, false), None);
        assert_eq!(l.pass(9, 1, false), None);
        assert_eq!(l.pass(2, 1, false), None);
        assert_eq!(l.pass(4, 2, false), Some(9), "frame 1's longest, closed before 120 s");
        assert_eq!(l.pass(1, 3, true), Some(4), "frame 2's, closed after");
        assert_eq!((l.all.n, l.settled.n), (2, 1));
    }

    #[test]
    fn quantiles_are_bucket_edges() {
        let mut h = Hist::default();
        assert_eq!(h.quantile_ms(0.99), 0.0);
        for k in 0..100u64 {
            h.add(k * 1_000_000 + 50_000); // 0.05, 1.05, ..., 99.05 ms
        }
        assert_eq!(h.quantile_ms(0.5), 49.1);
        assert_eq!(h.quantile_ms(0.99), 98.1);
        assert_eq!(h.quantile_ms(1.0), 99.1);
        h.add(5_000_000_000);
        assert_eq!(h.quantile_ms(1.0), 2000.0, "past the last edge: the last bucket");
    }
}
