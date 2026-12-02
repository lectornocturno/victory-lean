//! The fixed fold of a title view heap larger than the host's (session D2, `docs/D1-HEAP-FOLD.md`
//! option 1): one piecewise map from title slot to host slot, fixed at device creation.
//!
//! - Title slots below `identity_end` (a chunk boundary at or below the host's room) keep their
//!   number.
//! - Title slots from `identity_end` to `top` (the title heap's end) move, in order, into the
//!   title's never-written stretches (the holes), filling the first hole and then the next.
//! - A title slot inside a hole has no host slot of its own (its host slot is a moved slot's): the
//!   descriptor sync does not make it (counted), and a shader that computes an index into a hole
//!   reads [`HeapFold::sink`], a host slot nothing is ever made in (null), which it counts.
//! - A title slot at or past `top` has none either: shaders read the null slot, as before.
//!
//! The translator folds the heap indices shaders compute ([`HeapFold::host`] as compares and
//! selects); the host folds table bases where a list binds them and makes each title slot's view
//! in its host slot. Two title slots outside the holes never share a host slot.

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
    /// Title slots below keep their number; a multiple of the chunk.
    pub identity_end: u32,
    /// The title heap's slots: at or past, no host slot.
    pub top: u32,
    /// The moved stretches, in title order; unused ones have `len` 0.
    pub moves: [Move; 2],
    /// The holes, `(start, len)` in title slots: never written by the title.
    pub holes: [(u32, u32); 2],
    /// The host slot a computed index into a hole reads: `identity_end`, the first host slot past
    /// the identity piece (below the room), which no title slot maps to and nothing makes (null
    /// from the start).
    pub sink: u32,
    /// The host heap's null slot (its last).
    pub null: u32,
}

/// What a descriptor table's slots fold to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    /// All its slots in one piece: its host base.
    Folded(u32),
    /// Its first and last slot lie in different pieces (or its last has no host slot): the
    /// first's host base, and the slots past the piece read the wrong views (counted).
    Crosses(u32),
    /// Its first slot has no host slot: the table reads the null slot.
    Null,
}

impl HeapFold {
    /// The fold of a title heap of `top` slots into a host heap whose title slots are
    /// `[0, room)` (the null slot `null` and anything of the host's own above them), with the
    /// title's holes `holes` (`(start, len)`, chunk-aligned, below the identity piece, in title
    /// order). None when no fold is needed (`top <= room`) or the holes cannot take what lies
    /// past the identity piece.
    pub fn new(top: u32, room: u32, null: u32, holes: [(u32, u32); 2], chunk: u32) -> Option<HeapFold> {
        let chunk = chunk.max(1);
        if top <= room || room > null {
            return None;
        }
        // (Below the room even when it lies on a chunk: the sink, the first host slot past the
        // identity piece, must be none of the host's own slots above the room.)
        let identity_end = room.saturating_sub(1) / chunk * chunk;
        // Holes: in order, chunk-aligned, inside the identity piece, apart.
        let mut end = 0;
        for &(start, len) in &holes {
            if len == 0 {
                continue;
            }
            if start < end || start % chunk != 0 || len % chunk != 0 || start.checked_add(len)? > identity_end {
                return None;
            }
            end = start + len;
        }
        let mut left = top - identity_end;
        let mut from = identity_end;
        let mut moves = [Move::default(); 2];
        for (m, &(start, len)) in moves.iter_mut().zip(&holes) {
            let n = left.min(len);
            *m = Move { from, len: n, to: start };
            from += n;
            left -= n;
        }
        (left == 0).then_some(HeapFold { identity_end, top, moves, holes, sink: identity_end, null })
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
        self.moves.iter().position(|m| t.wrapping_sub(m.from) < m.len).map(|n| n + 1)
    }

    /// The fold of a table whose slots run from title slot `first` to `last` (inclusive).
    pub fn table(&self, first: u32, last: u32) -> Table {
        let Some(base) = self.host(first) else { return Table::Null };
        if self.piece(first) == self.piece(last.max(first)) { Table::Folded(base) } else { Table::Crosses(base) }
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

#[cfg(test)]
mod tests {
    use super::*;

    const C: u32 = 2048;
    /// The house's title heap (`docs/D1-HEAP-FOLD.md`): 608 chunks, holes at chunks 67-159 and
    /// 167-175 (chunk 66 left out after a title write into 0x21000, digest 51); the card's largest heap 1,041,451 views (D2's probe), whose last is the null slot:
    /// title slots below it.
    const TOP: u32 = 1_245_184;
    const HOLES: [(u32, u32); 2] = [(0x21800, 190_464), (0x53800, 18_432)];
    const NULL: u32 = 1_041_450;

    fn house() -> HeapFold {
        HeapFold::new(TOP, NULL, NULL, HOLES, C).expect("fits")
    }

    #[test]
    fn the_house_fits_with_two_chunks_spare() {
        let f = house();
        assert_eq!(f.identity_end, 1_040_384);
        assert_eq!(f.moves[0], Move { from: 1_040_384, len: 190_464, to: 0x21800 });
        assert_eq!(f.moves[1], Move { from: 1_230_848, len: 14_336, to: 0x53800 });
        assert_eq!(HOLES[1].1 - f.moves[1].len, 2 * C, "spare");
        assert_eq!(f.sink, 1_040_384);
    }

    #[test]
    fn every_title_slot_outside_the_holes_has_its_own_host_slot_below_the_null_slot() {
        let f = house();
        let mut seen = vec![false; NULL as usize + 1];
        for t in 0..TOP {
            match f.host(t) {
                Some(h) => {
                    assert!(h < f.identity_end, "slot {t} -> {h}: past the identity piece");
                    assert!(!seen[h as usize], "host slot {h} twice (title {t})");
                    seen[h as usize] = true;
                    assert_eq!(f.shader(t), h);
                }
                None => {
                    assert!(f.in_hole(t), "title {t} lost");
                    assert_eq!(f.shader(t), f.sink);
                }
            }
        }
        // The hole host slots not filled are the spare: never a title slot's.
        let spare = (0..f.identity_end).filter(|&h| !seen[h as usize]).count() as u32;
        assert_eq!(spare, 2 * C);
        assert!(!seen[f.sink as usize] && !seen[f.null as usize]);
    }

    #[test]
    fn indices_at_or_past_the_top_read_null() {
        let f = house();
        for t in [TOP, TOP + 1, u32::MAX] {
            assert_eq!(f.host(t), None);
            assert_eq!(f.shader(t), NULL);
        }
    }

    #[test]
    fn pieces_and_tables() {
        let f = house();
        assert_eq!(f.table(0x58000, 0x58004), Table::Folded(0x58000));
        // A ring table past the cap: in hole A.
        assert_eq!(f.table(1_040_384 + 0x7c0, 1_040_384 + 0x7c4), Table::Folded(0x21800 + 0x7c0));
        // Across the identity piece's end, and across the two moves.
        assert_eq!(f.table(1_040_383, 1_040_385), Table::Crosses(1_040_383));
        assert_eq!(f.table(1_230_847, 1_230_848), Table::Crosses(0x21800 + 190_463));
        // Running off the top: crosses; starting in a hole or past the top: null.
        assert_eq!(f.table(TOP - 1, TOP + 3), Table::Crosses(0x53800 + 14_335));
        assert_eq!(f.table(0x21800, 0x21804), Table::Null);
        // Chunk 66 (the slot the title wrote in D2's run 2) is its own again, below hole A.
        assert_eq!(f.host(0x21000), Some(0x21000));
        assert_eq!(f.table(0x21000, 0x21004), Table::Folded(0x21000));
        assert_eq!(f.table(0x217fc, 0x21801), Table::Crosses(0x217fc));
        assert_eq!(f.table(TOP, TOP + 1), Table::Null);
    }

    #[test]
    fn no_fold_when_it_fits_or_the_holes_are_short() {
        assert_eq!(HeapFold::new(900_000, NULL, NULL, HOLES, C), None, "fits as it is");
        // At the portable 1,000,000 the holes are short (D1: 245,442 needed).
        assert_eq!(HeapFold::new(TOP, 999_999, 999_999, HOLES, C), None);
        // Holes not on chunks, out of order, or above the identity piece.
        assert_eq!(HeapFold::new(TOP, NULL, NULL, [(0x21801, 190_464), (0x53800, 18_432)], C), None);
        assert_eq!(HeapFold::new(TOP, NULL, NULL, [(0x53800, 18_432), (0x21800, 190_464)], C), None);
        assert_eq!(HeapFold::new(TOP, NULL, NULL, [(0xfe000, 190_464), (0, 0)], C), None);
    }

    #[test]
    fn the_sink_stays_below_a_room_on_a_chunk() {
        // A room on a chunk boundary (host slots of its own from there): the identity piece ends a
        // chunk lower, so the sink is not the host's first own slot.
        let room = 1_040_384;
        let f = HeapFold::new(TOP, room, NULL, HOLES, C).expect("fits with one chunk less");
        assert!(f.sink < room);
        assert_eq!(f.identity_end, room - C);
    }

    #[test]
    fn the_host_s_own_slots_above_the_room_stay_out() {
        // M3's 257 views below the null slot: the room is 257 less, the identity piece the same.
        let f = HeapFold::new(TOP, NULL - 257, NULL, HOLES, C).expect("fits");
        assert_eq!(f.identity_end, 1_040_384);
        assert!(f.identity_end < NULL - 257);
    }

    #[test]
    fn the_word_tells_folds_apart() {
        let a = house();
        let b = HeapFold::new(TOP - C, NULL, NULL, HOLES, C).unwrap();
        assert_ne!(a.word(), b.word());
        for k in 0..2 {
            let mut c = a;
            c.moves[k].to += C;
            assert_ne!(a.word(), c.word(), "move {k}");
        }
        assert_ne!(a.word(), 0);
    }
}
