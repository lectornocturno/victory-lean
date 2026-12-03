//! 2.8l: the landing's slim path (`VICTORY_LAND_SLIM`, on unless 0 since 2.8l) and the pre-open
//! (`VICTORY_LAND_OPEN`, on unless 0 since 2.8l). Platform-free; tested natively.
//!
//! **Slim.** [`Spine::land_tile`](super::Spine) and `land_piece` copy "last sent" over the span from the
//! first block to the last, hold `later` as one byte a byte, replay the undo log over the whole span and
//! walk every differing byte three times. The slim path does the same work on the blocks only:
//! "last sent" of the blocks packed in one scratch, `later` a bitmask over the packed bytes, the undo
//! replay clipped to the blocks (newest entry first, as before), and the diff and the choice of what to
//! store word by word.
//!
//! **Byte-identical.** Today's stores are the maximal runs of "differs" cut at the bytes `later` marks.
//! Each cut piece ends at a `later` byte, an equal byte or the block's end, so the pieces are exactly the
//! maximal runs of `differs & !later` inside a block. They are stored in the same order (blocks as given,
//! runs ascending), each with the same `sent` write, and the counters are the same.
//!
//! **Pre-open.** [`Spine::open_tile`](super::Spine) is what a write fault does (its page's addresses open,
//! the page dirty) done before the landing's take of the tile, with no shard held.

use super::{Landing, Undo};

/// One run of a block's stores: its offset in the block and its length (at least 1). The layout is the
/// batched store's (`safe::store_runs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct Run {
    pub off: u32,
    pub len: u32,
}

/// Where a landing stores. One run a call (`run`), or the runs of one block in one (`runs`, 2.8l: the slim
/// path's; the default is a call a run, in the same order).
pub(crate) trait Store {
    fn run(&mut self, at: u64, bytes: &[u8], whole: bool);
    /// C10: right before a run is stored at `at` (not whole), "last sent" of
    /// its bytes as of the landing's `through` (what the harvests up to the
    /// batch read of title memory). Title memory that differs from it there
    /// is a title store no harvest has read: the run stores over it (the
    /// `land_clobber_bytes` counter). Nothing by default.
    fn over(&mut self, at: u64, then: &[u8]) {
        let _ = (at, then);
    }
    /// The runs of `block`, whose first byte is at title address `base` (ascending, not overlapping, never
    /// touching an equal byte: only these bytes may be written).
    fn runs(&mut self, base: u64, block: &[u8], runs: &[Run]) {
        for r in runs.iter().filter(|r| r.len > 0) {
            self.run(base + u64::from(r.off), &block[r.off as usize..(r.off + r.len) as usize], false);
        }
    }
    /// Merge mode (`harvest::merge`): what title memory holds at `at` now, into `dst`. False: it cannot
    /// be read (the default: a store that cannot read lands no pair).
    fn read(&mut self, at: u64, dst: &mut [u8]) -> bool {
        let _ = (at, dst);
        false
    }
}

impl<F: FnMut(u64, &[u8], bool)> Store for F {
    fn run(&mut self, at: u64, bytes: &[u8], whole: bool) {
        self(at, bytes, whole)
    }
}

use std::sync::OnceLock;

/// A setting that is on unless its value is `0` (as `VICTORY_SEALED_ONCE`, 2.8k).
pub(crate) fn on_unless_0(v: Option<&str>) -> bool {
    !v.is_some_and(|v| v.trim() == "0")
}

/// `VICTORY_LAND_SLIM`: on unless `0` (since 2.8l).
pub(crate) fn slim() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| on_unless_0(std::env::var("VICTORY_LAND_SLIM").ok().as_deref()))
}

/// `VICTORY_LAND_OPEN`: on unless `0` (since 2.8l).
pub(crate) fn open_on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| on_unless_0(std::env::var("VICTORY_LAND_OPEN").ok().as_deref()))
}

#[cfg(test)]
#[test]
fn the_slim_landing_and_the_pre_open_are_on_unless_the_setting_says_0() {
    assert!(on_unless_0(None), "unset: on");
    assert!(on_unless_0(Some("1")), "1: on");
    assert!(!on_unless_0(Some("0")), "0: the old landing");
    assert!(!on_unless_0(Some(" 0 ")), "0 with spaces: off");
}

/// Where one block sits: its offset in the tile, its length, its offset in the packed bytes.
#[derive(Clone, Copy, Default)]
struct Geo {
    start: usize,
    len: usize,
    p: usize,
}

/// The slim path's buffers, kept from take to take.
#[derive(Default)]
pub(super) struct Packed {
    /// "Last sent" of the blocks, one after the other.
    then: Vec<u8>,
    /// One bit a packed byte: a later harvest sent it.
    later: Vec<u64>,
    geo: Vec<Geo>,
    runs: Vec<Run>,
}

const LO7: u64 = 0x7f7f_7f7f_7f7f_7f7f;
const HI: u64 = 0x8080_8080_8080_8080;

/// Bit `k` of the result: byte `k` (little-endian) of `x` is not zero.
#[inline]
pub(super) fn nonzero_bytes(x: u64) -> u32 {
    // (`(x & LO7) + LO7` carries into bit 7 of a byte whose low 7 bits are not all 0; `| x` adds the bit 7 itself.)
    let y = (((x & LO7) + LO7) | x) & HI;
    (((y >> 7).wrapping_mul(0x0102_0408_1020_4080)) >> 56) as u32
}

#[inline]
fn load(b: &[u8], i: usize) -> u64 {
    match b.get(i..i + 8) {
        Some(w) => u64::from_le_bytes(w.try_into().expect("8 bytes")),
        None => {
            let mut w = [0u8; 8];
            w[..b.len() - i].copy_from_slice(&b[i..]);
            u64::from_le_bytes(w)
        }
    }
}

/// The 8 bits of `bits` from bit `pos` (those past the end read 0: the vector has a spare word).
#[inline]
fn bits8(bits: &[u64], pos: usize) -> u32 {
    let (w, b) = (pos >> 6, pos & 63);
    let mut v = bits[w] >> b;
    if b > 56 {
        v |= bits[w + 1] << (64 - b);
    }
    (v & 0xff) as u32
}

/// Sets bits `[lo, hi)`.
fn set_bits(bits: &mut [u64], lo: usize, hi: usize) {
    let mut i = lo;
    while i < hi {
        let (w, b) = (i >> 6, i & 63);
        let n = (64 - b).min(hi - i);
        let m = if n == 64 { u64::MAX } else { ((1u64 << n) - 1) << b };
        bits[w] |= m;
        i += n;
    }
}

/// What the landing of `blocks` (addresses rising, not overlapping, all in the tile at `tile`) stores, with
/// `sent` (the tile's bytes from tile offset `sent_off`) and the undo log `undo` (whole entries ruled out
/// by the caller): `store(a, bytes, false)` a run at a time, `sent` and `out.stored` updated. Returns the
/// number of runs and of calls of the store.
#[allow(clippy::too_many_arguments)]
pub(super) fn land(
    tile: u64,
    sent: &mut [u8],
    sent_off: usize,
    undo: &[Undo],
    blocks: &[(u64, &[u8])],
    store: &mut impl Store,
    pk: &mut Packed,
    out: &mut Landing,
) -> (u64, u64) {
    let Packed { then, later, geo, runs: rl } = pk;
    geo.clear();
    then.clear();
    for &(a, now) in blocks {
        let start = (a - tile) as usize;
        geo.push(Geo { start, len: now.len(), p: then.len() });
        then.extend_from_slice(&sent[start - sent_off..start - sent_off + now.len()]);
    }
    let total = then.len();
    later.clear();
    later.resize(total / 64 + 2, 0);
    // The undo log over the blocks only, newest entry first (so the oldest "before" wins).
    for u in undo.iter().rev() {
        for (f, old) in u.runs() {
            let t = f + old.len();
            // The first block that ends after the run starts.
            let mut k = geo.partition_point(|g| g.start + g.len <= f);
            while k < geo.len() && geo[k].start < t {
                let g = geo[k];
                let (f2, t2) = (f.max(g.start), t.min(g.start + g.len));
                if f2 < t2 {
                    let at = g.p + f2 - g.start;
                    then[at..at + (t2 - f2)].copy_from_slice(&old[f2 - f..t2 - f]);
                    set_bits(later, at, at + (t2 - f2));
                }
                k += 1;
            }
        }
    }
    let (mut runs, mut calls) = (0u64, 0u64);
    for (&(a, now), g) in blocks.iter().zip(geo.iter()) {
        let then = &then[g.p..g.p + g.len];
        rl.clear();
        let mut i = 0;
        while i < g.len {
            let x = load(now, i) ^ load(then, i);
            if x != 0 {
                // (Bytes past the block's end are 0 in both: never in the mask.)
                let mut m = nonzero_bytes(x) & !bits8(later, g.p + i) & 0xff;
                while m != 0 {
                    let tz = m.trailing_zeros();
                    let ones = (m >> tz).trailing_ones();
                    let (s, e) = ((i as u32) + tz, (i as u32) + tz + ones);
                    m &= !(((1u32 << ones) - 1) << tz);
                    // (A run that continues the last one only: a byte between them that is equal or
                    // `later` ends it.)
                    match rl.last_mut() {
                        Some(r) if r.off + r.len == s => r.len = e - r.off,
                        _ => rl.push(Run { off: s, len: e - s }),
                    }
                }
            }
            i += 8;
        }
        if rl.is_empty() {
            continue;
        }
        for r in rl.iter() {
            let (s, e) = (r.off as usize, (r.off + r.len) as usize);
            store.over(a + s as u64, &then[s..e]);
        }
        store.runs(a, now, rl);
        calls += 1;
        let sent_at = g.start - sent_off;
        for r in rl.iter() {
            let (s, e) = (r.off as usize, (r.off + r.len) as usize);
            sent[sent_at + s..sent_at + e].copy_from_slice(&now[s..e]);
            out.stored += u64::from(r.len);
        }
        runs += rl.len() as u64;
    }
    (runs, calls)
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;

    /// A small deterministic generator (splitmix64).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn n(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        /// `a` or `b`, evenly.
        fn either(&mut self, a: u64, b: u64) -> u64 {
            if self.n(2) == 0 { a } else { b }
        }
    }

    /// Bytes that differ only in the high bit, in the low bits, and not at all, all turn up.
    const ALPHA: [u8; 5] = [0, 1, 0x80, 0x81, 0xff];

    #[test]
    fn the_word_mask_is_exactly_the_differing_bytes() {
        let mut r = Rng(1);
        for case in 0..200_000 {
            let mut x = 0u64;
            for k in 0..8 {
                let b = match r.n(4) {
                    0 => 0,
                    1 => 0x80,
                    2 => r.n(256),
                    _ => 1 << r.n(8),
                };
                x |= b << (8 * k);
            }
            let naive = (0..8).fold(0u32, |m, k| m | (u32::from((x >> (8 * k)) & 0xff != 0) << k));
            assert_eq!(nonzero_bytes(x), naive, "case {case}: {x:#018x}");
        }
    }

    /// One tile's state, built twice.
    struct Case {
        kind: u64,
        sent: Vec<u8>,
        undo: Vec<(u64, Option<Vec<(usize, Vec<u8>)>>)>,
        after: u64,
    }

    fn make_case(r: &mut Rng) -> Case {
        let after = 10 + r.n(3);
        let kind = match r.n(12) {
            0 => 0, // no "last sent"
            1 => 1, // sealed
            2 => 2, // fetched since
            _ => 3,
        };
        let sent: Vec<u8> = (0..TILE).map(|_| ALPHA[r.n(ALPHA.len() as u64) as usize]).collect();
        let mut undo = Vec::new();
        for e in 0..r.n(5) {
            let epoch = after - 1 + e + r.n(3);
            if r.n(14) == 0 {
                undo.push((epoch, None));
            } else {
                let mut runs = Vec::new();
                let mut at = { let m = r.either(4096, TILE); r.n(m) } as usize;
                // Dense small runs, long runs and runs that reach the tile's end; they may overlap other epochs'.
                while at < TILE as usize && runs.len() < 40 {
                    let len = (1 + { let m = if r.n(4) == 0 { 3000 } else { 40 }; r.n(m) } as usize).min(TILE as usize - at);
                    runs.push((at, (0..len).map(|_| ALPHA[r.n(ALPHA.len() as u64) as usize]).collect::<Vec<u8>>()));
                    at += len + { let m = if r.n(3) == 0 { 6000 } else { 64 }; r.n(m) } as usize;
                }
                if r.n(6) == 0 {
                    let len = 1 + r.n(300) as usize;
                    runs.push((TILE as usize - len, (0..len).map(|_| ALPHA[r.n(ALPHA.len() as u64) as usize]).collect()));
                }
                undo.push((epoch, Some(runs)));
            }
        }
        Case { kind, sent, undo, after }
    }

    const BASE: u64 = 0x100_0000;

    fn build(case: &Case) -> Spine {
        let s = Spine::new(8 * TILE);
        s.set_card_lock(card_lock::SMALL);
        s.dir.add(BASE, 2 * TILE, RegionKind::Watched).unwrap();
        let mut c = s.card.lock(BASE, At::Test);
        let ct = c.entry(BASE).or_default();
        if case.kind != 0 {
            ct.sent = Some(case.sent.clone().into_boxed_slice());
        }
        match case.kind {
            1 => ct.label = Label::Sealed,
            2 => ct.fetched = case.after + 1,
            _ => {}
        }
        for (epoch, runs) in &case.undo {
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
        drop(c);
        s
    }

    /// `now` near "last sent": some bytes equal, some differ in the low bits, some only in the high bit.
    fn now_of(r: &mut Rng, sent: &[u8], at: usize, len: usize) -> Vec<u8> {
        let mode = r.n(4);
        (0..len)
            .map(|i| {
                let s = sent[at + i];
                match (mode, r.n(6)) {
                    (0, _) => ALPHA[r.n(5) as usize],
                    (_, 0) => s ^ 0x80,
                    (_, 1) => s ^ 1,
                    (_, 2) => r.n(256) as u8,
                    _ => s,
                }
            })
            .collect()
    }

    type Stores = Vec<(u64, Vec<u8>, bool)>;

    /// A store that takes the runs of a block in one call (as the readback's does), recording them as calls.
    #[derive(Default)]
    struct Batching {
        v: Stores,
        calls: usize,
        batches: usize,
        /// C10: what `over` was told, in order.
        overs: Vec<(u64, Vec<u8>)>,
    }
    impl Batching {
        /// C10: `over` names exactly the runs stored (not whole), each before
        /// its store, with "last sent" bytes that all differ from the stored ones.
        fn overs_match(&self) {
            let runs: Vec<&(u64, Vec<u8>, bool)> = self.v.iter().filter(|x| !x.2).collect();
            assert_eq!(self.overs.len(), runs.len(), "one `over` a run");
            for ((at, then), (a, b, _)) in self.overs.iter().zip(runs) {
                assert_eq!((*at, then.len()), (*a, b.len()), "`over` names the run stored");
                assert!(then.iter().zip(b).all(|(x, y)| x != y), "a stored byte differs from last sent");
            }
        }
    }
    impl Store for Batching {
        fn over(&mut self, at: u64, then: &[u8]) {
            self.overs.push((at, then.to_vec()));
        }
        fn run(&mut self, at: u64, bytes: &[u8], whole: bool) {
            self.calls += 1;
            self.v.push((at, bytes.to_vec(), whole));
        }
        fn runs(&mut self, base: u64, block: &[u8], runs: &[Run]) {
            self.batches += 1;
            assert!(!runs.is_empty());
            let mut end = 0;
            for r in runs {
                assert!(r.len >= 1 && r.off >= end, "ascending, not overlapping");
                end = r.off + r.len;
                self.v.push((base + u64::from(r.off), block[r.off as usize..end as usize].to_vec(), false));
            }
        }
    }

    fn dump(s: &Spine) -> (Option<Vec<u8>>, Vec<(u64, bool, Vec<u8>)>) {
        let c = s.card.lock(BASE, At::Test);
        let ct = &c[&BASE];
        (ct.sent.as_ref().map(|b| b.to_vec()), ct.undo.iter().map(|u| (u.epoch, u.whole, u.old.clone())).collect())
    }

    fn cases() -> usize {
        std::env::var("VICTORY_SLIM_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(3000)
    }

    fn seed() -> u64 {
        std::env::var("VICTORY_SLIM_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(0x51_1A_2E_8C)
    }

    /// Blocks of one tile: scattered, dense, first and last of the tile; of the compare's size and, now and
    /// then, of other lengths (rising, not overlapping).
    fn blocks_of(r: &mut Rng) -> Vec<(usize, usize)> {
        let nb = (TILE / compare::BLOCK) as usize;
        let mut picks: Vec<usize> = match r.n(5) {
            0 => (0..nb).collect(),                                  // every block
            1 => { let a = r.n(nb as u64) as usize; (a..nb.min(a + 1 + r.n(40) as usize)).collect() } // dense
            2 => vec![0, nb - 1],                                    // first and last
            3 => (0..1 + r.n(6)).map(|_| r.n(nb as u64) as usize).collect(),
            _ => (0..1 + r.n(90)).map(|_| r.n(nb as u64) as usize).collect(),
        };
        picks.sort_unstable();
        picks.dedup();
        let odd = r.n(5) == 0;
        let mut out: Vec<(usize, usize)> = Vec::new();
        for b in picks {
            let at = b * compare::BLOCK as usize;
            let len = if odd { (1 + r.n(compare::BLOCK) as usize).min(compare::BLOCK as usize) } else { compare::BLOCK as usize };
            out.push((at, len));
        }
        out
    }

    #[test]
    fn the_slim_landing_of_a_tile_is_byte_identical() {
        let seed0 = seed();
        for case_no in 0..cases() {
            let mut r = Rng(seed0 ^ (case_no as u64).wrapping_mul(0x1234_5678_9ABC_DEF1));
            let case = make_case(&mut r);
            let geo = blocks_of(&mut r);
            let nows: Vec<Vec<u8>> = geo.iter().map(|&(at, len)| now_of(&mut r, &case.sent, at, len)).collect();
            let blocks: Vec<(u64, &[u8])> = geo.iter().zip(&nows).map(|(&(at, _), b)| (BASE + at as u64, &b[..])).collect();
            let run = |slim: bool| {
                let s = build(&case);
                let mut stores: Stores = Vec::new();
                let mut scratch = LandScratch::default();
                let l = {
                    let mut c = s.card.lock(BASE, At::Test);
                    s.land_tile_mode(&mut c, BASE, &blocks, case.after, &mut |a, b: &[u8], w| stores.push((a, b.to_vec(), w)), &mut scratch, slim)
                };
                // The "last sent when the batch ran" and `later` of each block, as either path held them
                // (they decide nothing but which bytes are stored, and still must be equal).
                let mut held: Vec<(Vec<u8>, Vec<bool>)> = Vec::new();
                if slim {
                    if !scratch.slim.geo.is_empty() {
                        for g in &scratch.slim.geo {
                            let then = scratch.slim.then[g.p..g.p + g.len].to_vec();
                            let later = (0..g.len).map(|i| (scratch.slim.later[(g.p + i) >> 6] >> ((g.p + i) & 63)) & 1 == 1).collect();
                            held.push((then, later));
                        }
                    }
                } else if !scratch.then.is_empty() {
                    let lo = (blocks[0].0 - BASE) as usize;
                    for &(a, now) in &blocks {
                        let x0 = (a - BASE) as usize - lo;
                        held.push((scratch.then[x0..x0 + now.len()].to_vec(), scratch.later[x0..x0 + now.len()].to_vec()));
                    }
                }
                (stores, (l.stored, l.no_sent, l.whole_undo), dump(&s), held)
            };
            let (a, b) = (run(false), run(true));
            // The same, the slim path's runs of a block taken in one call.
            let s = build(&case);
            let mut bt = Batching::default();
            let l = {
                let mut c = s.card.lock(BASE, At::Test);
                s.land_tile_mode(&mut c, BASE, &blocks, case.after, &mut bt, &mut LandScratch::default(), true)
            };
            assert_eq!((&bt.v, (l.stored, l.no_sent, l.whole_undo), dump(&s)), (&a.0, a.1, a.2.clone()), "land_tile, batched: seed {seed0:#x}, case {case_no}");
            // C10: both paths tell `over` the same, right for each run.
            let s = build(&case);
            let mut b0 = Batching::default();
            {
                let mut c = s.card.lock(BASE, At::Test);
                s.land_tile_mode(&mut c, BASE, &blocks, case.after, &mut b0, &mut LandScratch::default(), false);
            }
            assert_eq!(b0.overs, bt.overs, "land_tile's over, slim or not: seed {seed0:#x}, case {case_no}");
            bt.overs_match();
            assert_eq!(bt.calls, 0, "no single run a call");
            assert!(bt.batches <= geo.len());
            assert_eq!(a, b, "land_tile: seed {seed0:#x}, case {case_no} (VICTORY_SLIM_SEED={seed0} VICTORY_SLIM_CASES={})", case_no + 1);
        }
    }

    #[test]
    fn the_slim_landing_of_a_piece_is_byte_identical() {
        let seed0 = seed();
        for case_no in 0..cases() {
            let mut r = Rng(seed0 ^ (case_no as u64).wrapping_mul(0x2468_ACE0_1357_9BDF) ^ 0xAAAA);
            let case = make_case(&mut r);
            // A piece of any length at any offset in the tile (the whole tile now and then).
            let (at, len) = match r.n(6) {
                0 => (0usize, TILE as usize),
                1 => (TILE as usize - 1 - r.n(70) as usize, 0),
                _ => (r.n(TILE) as usize, 1 + { let m = r.either(40, 5000); r.n(m) } as usize),
            };
            let len = if len == 0 { TILE as usize - at } else { len.min(TILE as usize - at) };
            let now = now_of(&mut r, &case.sent, at, len);
            let kind = if r.n(5) == 0 { Landed::CopyDest } else { Landed::Written };
            let run = |slim: bool| {
                let s = build(&case);
                let mut stores: Stores = Vec::new();
                let mut out = Landing::default();
                {
                    let mut c = s.card.lock(BASE, At::Test);
                    s.land_piece_mode(&mut c, kind, BASE + at as u64, &now, case.after, &mut |a, b: &[u8], w| stores.push((a, b.to_vec(), w)), &mut out, slim);
                }
                (stores, (out.stored, out.no_sent, out.whole_undo), dump(&s))
            };
            let (a, b) = (run(false), run(true));
            if kind == Landed::Written {
                let s = build(&case);
                let mut bt = Batching::default();
                let mut out = Landing::default();
                {
                    let mut c = s.card.lock(BASE, At::Test);
                    s.land_piece_mode(&mut c, kind, BASE + at as u64, &now, case.after, &mut bt, &mut out, true);
                }
                assert_eq!((&bt.v, (out.stored, out.no_sent, out.whole_undo), dump(&s)), (&a.0, a.1, a.2.clone()), "land_piece, batched: seed {seed0:#x}, case {case_no}");
                // C10: both paths tell `over` the same, right for each run.
                let s = build(&case);
                let mut b0 = Batching::default();
                let mut out = Landing::default();
                {
                    let mut c = s.card.lock(BASE, At::Test);
                    s.land_piece_mode(&mut c, kind, BASE + at as u64, &now, case.after, &mut b0, &mut out, false);
                }
                assert_eq!(b0.overs, bt.overs, "land_piece's over, slim or not: seed {seed0:#x}, case {case_no}");
                bt.overs_match();
                assert!(bt.batches <= 1);
            }
            assert_eq!(a, b, "land_piece: seed {seed0:#x}, case {case_no} (VICTORY_SLIM_SEED={seed0} VICTORY_SLIM_CASES={})", case_no + 1);
        }
    }

    /// A `Protect` that remembers which addresses are read-only.
    #[derive(Default)]
    struct Prot {
        readonly: std::collections::HashSet<usize>,
    }
    impl crate::memory::physical::Protect for Prot {
        fn protect(&mut self, at: usize, len: usize, readonly: bool) -> bool {
            for at in (at..at + len.max(TILE as usize)).step_by(TILE as usize) {
                if readonly { self.readonly.insert(at) } else { self.readonly.remove(&at) };
            }
            true
        }
        fn noaccess(&mut self, at: usize, _len: usize) -> bool {
            self.readonly.remove(&at);
            true
        }
    }

    /// o: the pre-open does the fault's work before the landing's store (the fault path itself, an
    /// exception in a guarded page, is Windows-only and not testable here: what is tested is its effect,
    /// the page open at the store and dirty after, the aliases open too). With no pre-open the page is
    /// still guarded at the store (it would fault); a re-guard between the open and the store leaves
    /// the page guarded again; stores are the same bytes either way.
    #[test]
    fn the_pre_open_opens_and_dirties_the_page_before_the_store() {
        let t = BASE as usize;
        let alias = 0x300_0000usize;
        let case = {
            let mut r = Rng(7);
            let mut c = make_case(&mut r);
            c.kind = 3;
            c.undo.clear();
            c
        };
        let now: Vec<u8> = case.sent.iter().map(|b| b ^ 1).collect();
        let block = [(BASE, &now[..256])];
        let run = |open: bool| {
            let s = build(&case);
            let mut os = Prot::default();
            {
                let mut p = s.physical_at(At::Test);
                p.view(t, TILE as usize, 5, 0);
                p.view(alias, TILE as usize, 5, 0);
                p.take_dirty(&mut os, |_| true); // guarded, clean
                assert!(os.readonly.contains(&t) && os.readonly.contains(&alias));
            }
            let mut seen = Vec::new();
            let mut blocks = block;
            let mut opener = |tile: u64| s.open_tile(tile, &mut os);
            // (The store checks the page's state as a store would meet it.)
            let l = s.land_blocks_with(&mut blocks, case.after, &mut |a, b: &[u8], _| seen.push((a, b.to_vec())), if open { Some(&mut opener) } else { None });
            (l.stored, seen)
        };
        // Without: guarded at the store. With: open at the store, aliases too, and dirty.
        let probe = |open: bool| {
            let s = build(&case);
            let mut os = Prot::default();
            let page;
            {
                let mut p = s.physical_at(At::Test);
                p.view(t, TILE as usize, 5, 0);
                p.view(alias, TILE as usize, 5, 0);
                p.take_dirty(&mut os, |_| true);
                page = p.page_at(t).unwrap();
            }
            let mut blocks = block;
            let (mut guarded_at_store, mut aliases_open) = (None, None);
            {
                let mut opener = |tile: u64| s.open_tile(tile, &mut os);
                let (g, a) = (&mut guarded_at_store, &mut aliases_open);
                let sp = &s;
                s.land_blocks_with(&mut blocks, case.after, &mut |_, _: &[u8], _| {
                    *g = Some(sp.physical_at(At::Test).is_guarded(page));
                }, if open { Some(&mut opener) } else { None });
                *a = Some(());
            }
            let dirty = s.physical_at(At::Test).dirty_count();
            (guarded_at_store, os.readonly.contains(&t) || os.readonly.contains(&alias), dirty)
        };
        let (g0, ro0, d0) = probe(false);
        let (g1, ro1, d1) = probe(true);
        assert_eq!(g0, Some(true), "without o the page is guarded at the store (a fault)");
        assert!(ro0 && d0 == 0, "and nothing opened it here");
        assert_eq!(g1, Some(false), "with o it is open at the store");
        assert!(!ro1, "with its alias");
        assert_eq!(d1, 1, "and dirty");
        assert_eq!(run(false), run(true), "the same stores");
        // A sealed page is not opened or dirtied.
        let s = build(&case);
        let mut os = Prot::default();
        {
            let mut p = s.physical_at(At::Test);
            p.view(t, TILE as usize, 5, 0);
            p.take_dirty(&mut os, |_| true);
            let page = p.page_at(t).unwrap();
            p.seal(page, t, &mut os, |a| a == t).unwrap();
        }
        assert!(!s.open_tile(BASE, &mut os));
        assert_eq!(s.physical_at(At::Test).dirty_count(), 0);
        // A re-guard between the open and the store: guarded again at the store.
        let mut os = Prot::default();
        {
            let mut p = s.physical_at(At::Test);
            p.view(t + 4 * TILE as usize, TILE as usize, 6, 0);
        }
        assert!(s.open_tile(BASE + 4 * TILE, &mut os));
        let regd = s.physical_at(At::Test).take_dirty(&mut os, |_| true);
        assert!(!regd.is_empty() && os.readonly.contains(&(t + 4 * TILE as usize)));
    }
}
