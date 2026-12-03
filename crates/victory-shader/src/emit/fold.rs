//! The fixed fold of a title view heap larger than the host's (sessions D2 and N2,
//! `docs/D1-HEAP-FOLD.md` option 1): one piecewise map from title slot to host slot, fixed at
//! device creation.
//!
//! - Title slots below `identity_end` (at or below the host's room, less the first twin and the
//!   sink) keep their number.
//! - Title slots from `identity_end` to `top` (the title heap's end) move, in order, into the
//!   title's never-used stretches (the holes), filling the first hole and then the next.
//! - **Twins (N2):** the title's descriptor tables do cross chunk edges (digest 52), so a seam
//!   between two pieces would split a table. Behind each piece that another follows, the host keeps
//!   a second copy (the twin) of the first `twin` title slots past the seam: host slots
//!   `identity_end..identity_end + twin` for the identity piece, and the `twin` host slots right
//!   after a move's end for each move but the last. A table that starts in a piece and reaches at
//!   most `twin` slots past its end reads on, contiguously, into the twin. The descriptor sync
//!   writes such a slot twice (its own host slot and its twin); shaders' computed indices read its
//!   own host slot.
//! - A title slot inside a hole has no host slot of its own (its host slot is a moved slot's or a
//!   twin's): the descriptor sync does not make it (counted), and a shader that computes an index
//!   into a hole reads [`HeapFold::sink`], a host slot nothing is ever made in (null), which it
//!   counts.
//! - A title slot at or past `top` has none either: shaders read the null slot, as before.
//!
//! The translator folds the heap indices shaders compute ([`HeapFold::host`] as compares and
//! selects); the host folds table bases where a list binds them and makes each title slot's view
//! in its host slot (and its twin). Two title slots outside the holes never share a host slot, and
//! no twin is any title slot's own host slot.

/// Holes and moves a fold has room for.
pub const PIECES: usize = 4;

/// One moved stretch: title slots `[from, from + len)` to host slots `[to, to + len)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Move {
    pub from: u32,
    pub len: u32,
    pub to: u32,
}

/// See the module. Plain data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapFold {
    /// Title slots below keep their number.
    pub identity_end: u32,
    /// The title heap's slots: at or past, no host slot.
    pub top: u32,
    /// The moved stretches, in title order; unused ones have `len` 0.
    pub moves: [Move; PIECES],
    /// The holes, `(start, len)` in title slots: never used by the title; unused ones `(0, 0)`.
    pub holes: [(u32, u32); PIECES],
    /// Title slots past each seam kept twice (0: none; a seam then splits any table across it).
    pub twin: u32,
    /// The host slot a computed index into a hole reads: `identity_end + twin`, the first host slot
    /// past the identity piece's twin (below the room), which no title slot maps to and nothing
    /// makes (null from the start).
    pub sink: u32,
    /// The host heap's null slot (its last).
    pub null: u32,
}

/// What a descriptor table's slots fold to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    /// All its slots read right from its host base on (inside one piece, or reaching into the
    /// twin behind it).
    Folded(u32),
    /// It reaches past its piece's end and the twin behind it (or its last has no host slot):
    /// the first's host base, and the slots past the twin read the wrong views (counted).
    Crosses(u32),
    /// Its first slot has no host slot: the table reads the null slot.
    Null,
}

impl HeapFold {
    /// The fold of a title heap of `top` slots into a host heap whose title slots are
    /// `[0, room)` (the null slot `null` and anything of the host's own above them), with the
    /// title's holes `holes` (`(start, len)`, below the identity piece, apart, filled in the order
    /// given; at most [`PIECES`]), twins of `twin` slots behind each seam, and the identity piece ending on
    /// a multiple of `chunk`. None when no fold is needed (`top <= room`) or the holes cannot take
    /// what lies past the identity piece (with the twins).
    pub fn new(top: u32, room: u32, null: u32, holes: &[(u32, u32)], chunk: u32, twin: u32) -> Option<HeapFold> {
        let chunk = chunk.max(1);
        if top <= room || room > null || holes.len() > PIECES {
            return None;
        }
        // The identity piece, its twin and the sink below the room (the sink must be none of the
        // host's own slots above it).
        let identity_end = room.checked_sub(twin + 1)? / chunk * chunk;
        // Holes: inside the identity piece, apart (in any order: the moves fill them in the order
        // given).
        let mut hs = [(0, 0); PIECES];
        for (k, &(start, len)) in holes.iter().enumerate() {
            if len == 0 {
                continue;
            }
            if start.checked_add(len)? > identity_end || hs[..k].iter().any(|&(s, l)| l > 0 && start < s + l && s < start + len) {
                return None;
            }
            hs[k] = (start, len);
        }
        let mut left = top - identity_end;
        let mut from = identity_end;
        // (Moves packed from the first: the used ones come first.)
        let mut moves = [Move::default(); PIECES];
        let mut k = 0;
        for &(start, len) in &hs {
            if left == 0 || len == 0 {
                continue;
            }
            // The last piece needs no twin behind it; any other keeps `twin` slots of its hole.
            let n = if left <= len { left } else { len.saturating_sub(twin) };
            if n == 0 {
                continue;
            }
            moves[k] = Move { from, len: n, to: start };
            k += 1;
            from += n;
            left -= n;
        }
        // A twin copies the first `twin` slots of the next piece only: each piece after a seam is
        // at least that long, or runs to the top.
        if moves[..k].iter().any(|m| m.len < twin && m.from + m.len < top) {
            return None;
        }
        (left == 0).then_some(HeapFold { identity_end, top, moves, holes: hs, twin, sink: identity_end + twin, null })
    }

    /// The host slot of title slot `t`: None inside a hole and at or past the top.
    pub fn host(&self, t: u32) -> Option<u32> {
        if t >= self.top || self.in_hole(t) {
            return None;
        }
        if t < self.identity_end {
            return Some(t);
        }
        self.moves.iter().find(|m| t.wrapping_sub(m.from) < m.len).map(|m| m.to + (t - m.from))
    }

    /// The twin host slot of title slot `t`: the copy behind the piece before the seam `t` lies
    /// just past (within `twin` slots). None for most slots.
    pub fn twin_of(&self, t: u32) -> Option<u32> {
        if self.twin == 0 || t >= self.top || self.in_hole(t) {
            return None;
        }
        if t.wrapping_sub(self.identity_end) < self.twin {
            return Some(t);
        }
        let used = self.moves.iter().filter(|m| m.len > 0).count();
        self.moves[..used.saturating_sub(1)]
            .iter()
            .find(|m| t.wrapping_sub(m.from + m.len) < self.twin)
            .map(|m| m.to + m.len + (t - (m.from + m.len)))
    }

    /// The host slots title slot `t`'s view is made in: its own, and its twin.
    pub fn hosts(&self, t: u32) -> [Option<u32>; 2] {
        [self.host(t), self.twin_of(t)]
    }

    /// Whether title slot `t` is inside a hole.
    pub fn in_hole(&self, t: u32) -> bool {
        self.holes.iter().any(|&(s, l)| t.wrapping_sub(s) < l)
    }

    /// What a shader computing title index `t` reads: [`HeapFold::host`], the sink for a hole,
    /// the null slot at or past the top. (The translator emits this.)
    pub fn shader(&self, t: u32) -> u32 {
        if t >= self.top {
            self.null
        } else if self.in_hole(t) {
            self.sink
        } else {
            self.host(t).unwrap_or(self.null)
        }
    }

    /// The piece title slot `t` is in: 0 identity, 1 + n the n-th move; None in a hole or past
    /// the top.
    pub fn piece(&self, t: u32) -> Option<usize> {
        if t >= self.top || self.in_hole(t) {
            return None;
        }
        if t < self.identity_end {
            return Some(0);
        }
        self.moves.iter().position(|m| m.len > 0 && t.wrapping_sub(m.from) < m.len).map(|n| n + 1)
    }

    /// The title slot piece `p`'s slots end at, and whether a twin follows it.
    fn piece_end(&self, p: usize) -> (u32, bool) {
        let used = self.moves.iter().filter(|m| m.len > 0).count();
        match p {
            0 => (self.identity_end, used > 0),
            _ => {
                let m = self.moves[p - 1];
                (m.from + m.len, p < used)
            }
        }
    }

    /// The fold of a table whose slots run from title slot `first` to `last` (inclusive).
    pub fn table(&self, first: u32, last: u32) -> Table {
        let Some(base) = self.host(first) else { return Table::Null };
        let Some(p) = self.piece(first) else { return Table::Null };
        let (end, twinned) = self.piece_end(p);
        let last = last.max(first);
        // (A hole inside the identity piece that the table runs into: its slots there read moved
        // views.)
        let in_piece = last.min(end - 1);
        if self.holes.iter().any(|&(s, l)| l > 0 && s <= in_piece && first < s + l) {
            return Table::Crosses(base);
        }
        if last < end || (twinned && last - end < self.twin && last < self.top) {
            Table::Folded(base)
        } else {
            Table::Crosses(base)
        }
    }

    /// A word for a translation cache's key (0 is never returned).
    pub fn word(&self) -> u32 {
        let mut h: u32 = 0x811c_9dc5;
        let mut eat = |v: u32| {
            for b in v.to_le_bytes() {
                h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
            }
        };
        eat(self.identity_end);
        eat(self.top);
        for m in &self.moves {
            eat(m.from);
            eat(m.len);
            eat(m.to);
        }
        for &(s, l) in &self.holes {
            eat(s);
            eat(l);
        }
        eat(self.twin);
        eat(self.sink);
        eat(self.null);
        h.max(1)
    }
}

static FOLD: std::sync::RwLock<Option<HeapFold>> = std::sync::RwLock::new(None);

std::thread_local! {
    /// What this thread's translations emitted of the fold: computed indices folded, alarms placed
    /// in a branch, alarms placed without one (tests and diagnostics: [`take_fold_stats`]).
    static STATS: std::cell::Cell<[u32; 3]> = const { std::cell::Cell::new([0; 3]) };
}

/// Notes one emission of kind `k` ([`take_fold_stats`]).
pub(crate) fn note(k: usize) {
    STATS.with(|s| {
        let mut v = s.get();
        v[k] += 1;
        s.set(v);
    });
}

/// What this thread's translations emitted of the fold since the last call: computed indices
/// folded, hole alarms placed in a branch, hole alarms placed without one.
pub fn take_fold_stats() -> [u32; 3] {
    STATS.with(|s| s.replace([0; 3]))
}

/// The fold shaders translated from now on apply to heap indices they compute (None: none). Set
/// at device creation, before any pipeline, with the view heap limit.
pub fn set_view_heap_fold(fold: Option<HeapFold>) {
    *FOLD.write().unwrap_or_else(|e| e.into_inner()) = fold;
}

/// See [`set_view_heap_fold`].
pub fn view_heap_fold() -> Option<HeapFold> {
    *FOLD.read().unwrap_or_else(|e| e.into_inner())
}

static NO_ALARMS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the hole alarms are left out of translations (`Lower::hole_alarm`): the fold's
/// indices into a hole still read the sink, nothing counts them. The translator's own default is
/// false (alarms placed); the new core sets it true unless `VICTORY_HOLE_ALARMS=1`
/// (`victory-gpu2` `descriptor::fold::init`). In the translation cache's key (`host_settings`).
pub fn set_no_hole_alarms(off: bool) {
    NO_ALARMS.store(off, std::sync::atomic::Ordering::Relaxed);
}

/// See [`set_no_hole_alarms`].
pub fn no_hole_alarms() -> bool {
    NO_ALARMS.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: u32 = 2048;
    /// The house's title heap (`docs/D1-HEAP-FOLD.md`): 608 chunks; the card's largest heap
    /// 1,041,451 views (D2's probe), whose last is the null slot: title slots below it.
    const TOP: u32 = 1_245_184;
    const NULL: u32 = 1_041_450;
    /// D2's holes (chunks 66-159 and 167-175), and N2's twin (the longest table seen, 258, less 1).
    const D2: [(u32, u32); 2] = [(0x21000, 192_512), (0x53800, 18_432)];
    const TWIN: u32 = 257;

    fn d2() -> HeapFold {
        HeapFold::new(TOP, NULL, NULL, &D2, C, 0).expect("fits")
    }

    fn twinned() -> HeapFold {
        HeapFold::new(TOP, NULL, NULL, &D2, C, TWIN).expect("fits")
    }

    /// Every title slot outside the holes has its own host slot below the room, none twice; no
    /// twin is a title slot's own host slot; each twin is unique; the sink and null are neither.
    fn check_unique(f: &HeapFold) {
        let mut own = vec![false; NULL as usize + 1];
        let mut twin = vec![false; NULL as usize + 1];
        for t in 0..TOP {
            match f.host(t) {
                Some(h) => {
                    assert!(h < f.sink, "slot {t} -> {h}: at or past the sink");
                    assert!(!own[h as usize], "host slot {h} twice (title {t})");
                    own[h as usize] = true;
                    assert_eq!(f.shader(t), h);
                }
                None => {
                    assert!(f.in_hole(t), "title {t} lost");
                    assert_eq!(f.shader(t), f.sink);
                    assert_eq!(f.twin_of(t), None);
                }
            }
            if let Some(h) = f.twin_of(t) {
                assert!(!twin[h as usize], "twin slot {h} twice (title {t})");
                twin[h as usize] = true;
            }
        }
        for h in 0..=NULL as usize {
            assert!(!(own[h] && twin[h]), "host slot {h} is a title slot's own and a twin");
        }
        for h in [f.sink, f.null] {
            assert!(!own[h as usize] && !twin[h as usize], "sink or null slot {h} used");
        }
    }

    #[test]
    fn d2_s_layout_without_twins_is_as_before() {
        let f = d2();
        assert_eq!(f.identity_end, 1_040_384);
        assert_eq!(f.moves[0], Move { from: 1_040_384, len: 192_512, to: 0x21000 });
        assert_eq!(f.moves[1], Move { from: 1_232_896, len: 12_288, to: 0x53800 });
        assert_eq!(f.moves[2].len, 0);
        assert_eq!(f.sink, 1_040_384);
        check_unique(&f);
        assert_eq!(f.twin_of(1_040_384), None);
    }

    #[test]
    fn twins_sit_behind_each_seam_and_no_slot_is_shared() {
        let f = twinned();
        assert_eq!(f.identity_end, 1_040_384);
        assert_eq!(f.sink, 1_040_384 + TWIN);
        assert_eq!(f.moves[0], Move { from: 1_040_384, len: 192_512 - TWIN, to: 0x21000 });
        let s1 = 1_040_384 + 192_512 - TWIN;
        assert_eq!(f.moves[1], Move { from: s1, len: TOP - s1, to: 0x53800 });
        check_unique(&f);
        // Identity seam: title slots just past it twice, the twin at their own number.
        assert_eq!(f.hosts(1_040_384), [Some(0x21000), Some(1_040_384)]);
        assert_eq!(f.hosts(1_040_384 + TWIN - 1), [Some(0x21000 + TWIN - 1), Some(1_040_384 + TWIN - 1)]);
        assert_eq!(f.twin_of(1_040_384 + TWIN), None);
        // The seam between the moves: the twin right after the first move's host end.
        assert_eq!(f.hosts(s1), [Some(0x53800), Some(0x21000 + 192_512 - TWIN)]);
        assert_eq!(f.twin_of(s1 + TWIN), None);
        // No twin after the last piece, none before a seam.
        assert_eq!(f.twin_of(TOP - 1), None);
        assert_eq!(f.twin_of(1_040_383), None);
    }

    #[test]
    fn tables_read_on_into_a_twin_and_cross_past_it() {
        let f = twinned();
        let s1 = f.moves[1].from;
        assert_eq!(f.table(0x58000, 0x58004), Table::Folded(0x58000));
        // Across the identity seam, within the twin: folded at its own base.
        assert_eq!(f.table(1_040_383, 1_040_385), Table::Folded(1_040_383));
        assert_eq!(f.table(1_040_383 - 30, 1_040_384 + TWIN - 1), Table::Folded(1_040_383 - 30));
        assert_eq!(f.table(1_040_383, 1_040_384 + TWIN), Table::Crosses(1_040_383));
        // Across the seam between the moves.
        let h = f.host(s1 - 1).unwrap();
        assert_eq!(f.table(s1 - 1, s1 + 10), Table::Folded(h));
        assert_eq!(f.table(s1 - 1, s1 + TWIN - 1), Table::Folded(h));
        assert_eq!(f.table(s1 - 1, s1 + TWIN), Table::Crosses(h));
        // Reading host slots contiguously from the base gives each title slot's view: own or twin.
        for (first, last) in [(1_040_300, 1_040_384 + 200), (s1 - 5, s1 + 250)] {
            let Table::Folded(b) = f.table(first, last) else { panic!() };
            for t in first..=last {
                let h = b + (t - first);
                assert!(f.hosts(t).contains(&Some(h)), "title {t}: host {h} is neither its slot nor its twin");
            }
        }
        // Running from the identity piece into a hole: crosses (its slots there read moved views).
        assert_eq!(f.table(0x21000 - 2, 0x21000 + 1), Table::Crosses(0x21000 - 2));
        // Off the top, in a hole, past the top.
        assert_eq!(f.table(TOP - 1, TOP + 3), Table::Crosses(f.host(TOP - 1).unwrap()));
        assert_eq!(f.table(0x21000, 0x21004), Table::Null);
        assert_eq!(f.table(TOP, TOP + 1), Table::Null);
    }

    #[test]
    fn holes_need_no_chunk_and_more_than_two_work() {
        // N2's shape: hole A starting off a chunk, a small hole between, hole B.
        let holes = [(0x2140d, 0x4ffff - 0x2140d + 1 - 1000), (0x502ff, 737), (0x53717, 0x58000 - 0x53717)];
        let f = HeapFold::new(TOP, NULL - 257, NULL, &holes, C, TWIN).expect("fits");
        check_unique(&f);
        let used = f.moves.iter().filter(|m| m.len > 0).count();
        assert!(used >= 2);
        // Every seam's slots twice.
        for m in &f.moves[1..used] {
            assert!(f.twin_of(m.from).is_some());
        }
    }

    /// N2's layout at the house (`victory-gpu2` `fold::layout`): the identity piece up to the room
    /// less the twin and sink (off a chunk), hole B first with a twin behind it, the rest at the
    /// top of the title's shader-indexed pool (hole A's top), its bottom left to the pool.
    #[test]
    fn n2_s_layout_fills_hole_b_then_the_top_of_hole_a() {
        let room = NULL - 257;
        let ie = room - TWIN - 1;
        let b_take = 18_432 - TWIN;
        let a_len = TOP - ie - b_take;
        let holes = [(0x53800, 18_432), (0x50000 - a_len, a_len)];
        let f = HeapFold::new(TOP, room, NULL, &holes, 1, TWIN).expect("fits");
        assert_eq!(f.identity_end, ie);
        assert_eq!(f.sink, room - 1);
        assert_eq!(f.moves[0], Move { from: ie, len: b_take, to: 0x53800 });
        assert_eq!(f.moves[1], Move { from: ie + b_take, len: a_len, to: 0x50000 - a_len });
        assert_eq!(f.moves[1].from + f.moves[1].len, TOP);
        assert!(0x50000 - a_len >= 0x21000 + 6_000, "the pool keeps a margin above D2's hole A start");
        check_unique(&f);
        // The pool's slots below the moved block are its own (identity), not a hole.
        assert_eq!(f.host(0x21000), Some(0x21000));
        assert_eq!(f.host(0x50000 - a_len - 1), Some(0x50000 - a_len - 1));
        assert!(f.in_hole(0x50000 - a_len));
        // Both seams twinned; the seam off a chunk reads on into its twin.
        assert_eq!(f.twin_of(ie), Some(ie));
        assert_eq!(f.twin_of(ie + b_take), Some(0x53800 + b_take));
        assert_eq!(f.table(ie - 3, ie + 100), Table::Folded(ie - 3));
    }

    #[test]
    fn indices_at_or_past_the_top_read_null() {
        let f = twinned();
        for t in [TOP, TOP + 1, u32::MAX] {
            assert_eq!(f.host(t), None);
            assert_eq!(f.twin_of(t), None);
            assert_eq!(f.shader(t), NULL);
        }
    }

    #[test]
    fn no_fold_when_it_fits_or_the_holes_are_short() {
        assert_eq!(HeapFold::new(900_000, NULL, NULL, &D2, C, TWIN), None, "fits as it is");
        // At the portable 1,000,000 the holes are short (D1: 245,442 needed).
        assert_eq!(HeapFold::new(TOP, 999_999, 999_999, &D2, C, TWIN), None);
        // Holes overlapping, or above the identity piece (out of title order is allowed: filled
        // in the order given).
        assert!(HeapFold::new(TOP, NULL, NULL, &[(0x53800, 18_432), (0x21000, 192_512)], C, TWIN).is_some());
        assert_eq!(HeapFold::new(TOP, NULL, NULL, &[(0x21000, 192_512), (0x21000 + 192_511, 18_432)], C, TWIN), None);
        assert_eq!(HeapFold::new(TOP, NULL, NULL, &[(0xfe000, 192_512)], C, TWIN), None);
        // A piece after a seam shorter than the twin (its twin would run into the next piece).
        // (A hole of 400 takes 143 slots and keeps 257 for the twin behind them.)
        assert_eq!(HeapFold::new(TOP, NULL, NULL, &[(0x21000, 192_512), (0x50000, 400), (0x53800, 18_432)], C, TWIN), None);
        // A hole too small for any slot and a twin is passed over.
        assert!(HeapFold::new(TOP, NULL, NULL, &[(0x21000, 192_512), (0x50000, 200), (0x53800, 18_432)], C, TWIN).is_some());
        // Twins cost room: the identity piece's twin and sink below the room (a twin of 1,065 keeps
        // the identity piece's end; one longer takes a chunk off it), each later one in a hole.
        assert_eq!(HeapFold::new(TOP, NULL, NULL, &D2, C, 1_065).map(|f| f.identity_end), Some(1_040_384));
        assert_eq!(HeapFold::new(TOP, NULL, NULL, &D2, C, 1_066).map(|f| f.identity_end), Some(1_040_384 - C));
        // Past what the holes hold with a chunk less and the twin: none.
        assert_eq!(HeapFold::new(TOP, NULL, NULL, &D2, C, 8_000), None);
    }

    #[test]
    fn the_sink_stays_below_a_room_on_a_chunk() {
        let room = 1_040_384;
        let f = HeapFold::new(TOP, room, NULL, &D2, C, TWIN).expect("fits with one chunk less");
        assert!(f.sink < room);
        assert_eq!(f.identity_end, room - C);
    }

    #[test]
    fn the_host_s_own_slots_above_the_room_stay_out() {
        // M3's 257 views below the null slot: the room is 257 less; the twin and sink stay below it.
        let room = NULL - 257;
        let f = HeapFold::new(TOP, room, NULL, &D2, C, TWIN).expect("fits");
        assert_eq!(f.identity_end, 1_040_384);
        assert!(f.sink < room);
    }

    #[test]
    fn the_word_tells_folds_apart() {
        let a = twinned();
        let b = HeapFold::new(TOP - C, NULL, NULL, &D2, C, TWIN).unwrap();
        assert_ne!(a.word(), b.word());
        assert_ne!(a.word(), d2().word(), "twin");
        for k in 0..2 {
            let mut c = a;
            c.moves[k].to += C;
            assert_ne!(a.word(), c.word(), "move {k}");
        }
        assert_ne!(a.word(), 0);
    }
}
