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
//! **Wide submissions (the old core's rule, `victory-gpu` `draw.rs`
//! `heap_buffers`).** Their named ranges at every harvest; everything such a
//! program could pick, once a frame: the first harvest of a frame that serves
//! a wide piece looks at all bound memory. (The old core refreshed the heap's
//! buffer views once a frame and read loose memory live; here loose memory is
//! a copy too, so more of it can be a frame late.) `wide-all`: every harvest
//! that serves a wide piece looks at everything (the fallback).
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
    /// Every harvest looks at everything bound (today's scope; the default).
    All,
    /// Named ranges at every harvest; everything once a frame when a wide
    /// piece is served.
    Heap,
    /// Named ranges, and everything at every harvest that serves a wide piece.
    WideAll,
}

impl Mode {
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            Some("heap" | "1" | "on") => Mode::Heap,
            Some("wide-all") => Mode::WideAll,
            _ => Mode::All,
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

/// `VICTORY_SCOPE` (`all` by default; `heap`; `wide-all`), read once.
pub fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let m = Mode::parse(std::env::var("VICTORY_SCOPE").ok().as_deref());
        if m != Mode::All {
            tracing::warn!(target: "memory", "memory: VICTORY_SCOPE={}: a harvest looks only at what its submissions name (wide ones: everything once a frame{})", m.name(), if m == Mode::WideAll { ", here at every harvest" } else { "" });
        }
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

/// Which frame last had a harvest that looked at everything.
pub(crate) struct Rule {
    last_all: u64,
}

impl Default for Rule {
    fn default() -> Rule {
        Rule { last_all: u64::MAX }
    }
}

impl Rule {
    /// Whether a harvest begun in `frame` serving `acc` looks at everything.
    pub fn all(&mut self, mode: Mode, acc: &Acc, frame: u64) -> bool {
        let all = match mode {
            Mode::All => true,
            _ if acc.all => true,
            Mode::WideAll => acc.wide,
            Mode::Heap => acc.wide && self.last_all != frame,
        };
        if all {
            self.last_all = frame;
        }
        all
    }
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
    let all = rule.all(mode, &acc, frame);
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
    fn the_setting_is_all_unless_it_names_a_scope() {
        assert_eq!(Mode::parse(None), Mode::All);
        assert_eq!(Mode::parse(Some("all")), Mode::All);
        assert_eq!(Mode::parse(Some("heap")), Mode::Heap);
        assert_eq!(Mode::parse(Some("wide-all")), Mode::WideAll);
        assert_eq!(Mode::parse(Some("junk")), Mode::All);
    }

    #[test]
    fn all_mode_looks_at_everything_always() {
        let mut r = Rule::default();
        let mut acc = Acc::default();
        acc.add(reads(&[(0x1000, 4)], false));
        assert!(r.all(Mode::All, &acc, 1));
        assert!(r.all(Mode::All, &Acc::default(), 1));
    }

    #[test]
    fn a_wide_piece_brings_everything_once_a_frame() {
        let mut r = Rule::default();
        let mut wide = Acc::default();
        wide.add(reads(&[(0x1000, 4)], true));
        let mut narrow = Acc::default();
        narrow.add(reads(&[(0x1000, 4)], false));
        assert!(!r.all(Mode::Heap, &narrow, 5));
        assert!(r.all(Mode::Heap, &wide, 5), "the frame's first wide harvest");
        assert!(!r.all(Mode::Heap, &wide, 5), "once a frame");
        assert!(r.all(Mode::Heap, &wide, 6), "the next frame again");
        assert!(r.all(Mode::WideAll, &wide, 6), "the fallback: every time");
        assert!(!r.all(Mode::WideAll, &narrow, 6));
    }

    #[test]
    fn an_ask_that_does_not_say_brings_everything() {
        let mut r = Rule::default();
        let mut acc = Acc::default();
        acc.add(Ask::Nothing);
        assert!(!r.all(Mode::Heap, &acc, 1));
        acc.add(Ask::All);
        assert!(r.all(Mode::Heap, &acc, 1));
    }

    #[test]
    fn a_harvest_that_looked_at_everything_counts_as_the_frames_pass() {
        let mut r = Rule::default();
        let mut all = Acc::default();
        all.add(Ask::All);
        assert!(r.all(Mode::Heap, &all, 7));
        let mut wide = Acc::default();
        wide.add(reads(&[], true));
        assert!(!r.all(Mode::Heap, &wide, 7));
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
}
