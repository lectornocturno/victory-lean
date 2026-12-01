//! The descriptor sync's rounds with pre-rounds, **natively**: `sync::round`
//! itself needs the host (it is Windows-only), so this module runs the same
//! steps in the same order on the parts that need none, and checks what the
//! design promises (`sync`'s text, (a) to (c) and (e)).
//!
//! What is the real code here: the spine ([`Spine::pre_watch`],
//! [`Spine::early_seen`], [`Spine::harvest`] and its `Plan::seen`), the
//! records' ranges and the round's bookkeeping (`round::record_ranges`,
//! `parts_minus`, `ranges_union`, `ranges_minus`, `jobs`, `undone`), the
//! compare and the makes (`Book::compare`, `Session::quick`), the asked set
//! (`heap::Slots`). What stands in: title memory and write watching
//! (`FakeOs`), the host heap (`book::tests::Plain`), and [`Model::round`]
//! for the body of `sync::round` (one thread, its jobs in order; a test can
//! write between any two jobs, as the title does while a round runs).

use std::sync::Mutex;

use super::book::tests::{Plain, Slot, cache_slot, null_slot, texture_key, view_key, warm};
use super::book::{Book, Session};
use super::heap::Slots;
use super::record::VIEW_TAG;
use super::round::{self, Cached, Job, NullKind, Shape};
use crate::memory::harvest::tests::{FakeOs, apply, watched_and_bound};
use crate::memory::harvest::{Os, Ring, Spine};
use crate::memory::TILE;

const STEP: u64 = 32;
const BASE: u64 = 0x100_0000;
/// Tiles of the region; the heap starts 16 bytes in (records lie across
/// part and tile boundaries) and ends where the region does.
const TILES: u64 = 3;
const START: u64 = BASE + 16;
const COUNT: u32 = ((TILES * TILE - 16) / STEP) as u32;
/// View keys and texture-null keys the key cache knows.
const VIEWS: u32 = 64;
const TEXTURES: u32 = 8;

/// The title's side of the model: its memory and the heap's asked set.
struct Title<'a> {
    os: &'a mut FakeOs,
    asked: &'a Slots,
}

impl Title<'_> {
    /// The title's own byte copy of a record of `key` into slot `index`
    /// (0: plain data, no view).
    fn bytes(&mut self, index: u32, key: u64) {
        let mut record = [0x5au8; 12];
        if key != 0 {
            record[..4].copy_from_slice(&VIEW_TAG.to_le_bytes());
            record[4..].copy_from_slice(&key.to_le_bytes());
        }
        self.os.write(START + u64::from(index) * STEP, &record);
    }

    /// A view method: the record is written, then the slot is asked for.
    fn api(&mut self, index: u32, key: u64) {
        self.bytes(index, key);
        self.asked.put(index);
    }
}

/// What a round did.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
struct Did {
    /// Records compared, slots made (by the compare, by slot jobs), jobs
    /// not begun.
    looked: u64,
    made: u64,
    made_asked: u64,
    cut: u64,
}

struct Model {
    spine: Spine,
    os: FakeOs,
    ring: Mutex<Ring>,
    ring_memory: Vec<u8>,
    mirror: Vec<u8>,
    book: Book,
    w: Plain,
    asked: Slots,
    /// The heap's `left` ranges (`TitleHeap::left`).
    left: Vec<(u32, u32)>,
    epoch: u64,
    /// Records a compare job looks at, slots a slot job makes.
    shape: Shape,
}

fn key_of(record: &[u8]) -> u64 {
    let tag = u32::from_le_bytes(record[..4].try_into().unwrap());
    if tag == VIEW_TAG { u64::from_le_bytes(record[4..12].try_into().unwrap()) } else { 0 }
}

impl Model {
    fn new() -> Model {
        let spine = Spine::new(64 * TILE);
        watched_and_bound(&spine, BASE, TILES);
        let book = warm(COUNT, VIEWS, TEXTURES);
        // (As a host heap starts: every slot the null view.)
        book.show_all(round::shown(NullKind::VIEW, 0));
        let w = Plain::new(COUNT, 1 << 18);
        w.fill(null_slot(NullKind::VIEW));
        Model {
            spine,
            os: FakeOs::default(),
            ring: Mutex::new(Ring::new(32 * TILE)),
            ring_memory: vec![0; 32 * TILE as usize],
            mirror: vec![0; (TILES * TILE) as usize],
            book,
            w,
            asked: Slots::new(COUNT as usize),
            left: Vec::new(),
            epoch: 0,
            shape: Shape { inline: true, grain: 64, slots: 4 },
        }
    }

    fn title(&mut self) -> Title<'_> {
        Title { os: &mut self.os, asked: &self.asked }
    }

    /// The body of `sync::round`, in its order: the records of `found` are
    /// noted in `left` first; the asked set is taken before any record is
    /// read; the jobs run (`stop_before`: a harvest is asked for when job
    /// `n` would begin, so it and the later ones are not begun; `between`
    /// is called before each job that is, for the title's writes during the
    /// round); what was not done is kept (`round::undone`).
    fn round(&mut self, found: Vec<(u32, u32)>, pre: bool, stop_before: Option<usize>, between: &mut dyn FnMut(usize, &mut Title<'_>)) -> Did {
        let mut did = Did::default();
        self.left = round::ranges_union(&self.left, &found);
        let ranges = self.left.clone();
        if pre && ((ranges.is_empty() && self.asked.len() == 0) || stop_before == Some(0)) {
            return did;
        }
        let asked = self.asked.take();
        let jobs = round::jobs(vec![(0, ranges)], vec![(0, asked.clone(), false, true)], self.shape);
        let done: Vec<std::sync::atomic::AtomicBool> = jobs.iter().map(|_| std::sync::atomic::AtomicBool::new(false)).collect();
        for (n, job) in jobs.iter().enumerate() {
            if stop_before.is_some_and(|s| n >= s) {
                did.cut += 1;
                continue;
            }
            between(n, &mut Title { os: &mut self.os, asked: &self.asked });
            let s = &mut Session::new(&self.book, &self.w);
            match job {
                Job::Compare { pieces, .. } => {
                    for &(a, b) in pieces {
                        // (One read of the piece serves the compare and the makes.)
                        let mut bytes = vec![0u8; ((b - a) as u64 * STEP) as usize];
                        self.os.read((START + u64::from(a) * STEP) as usize, &mut bytes, true);
                        let mut changed = Vec::new();
                        self.book.compare(&self.w, &bytes, STEP as usize, a, &asked, &mut changed);
                        for &(index, key) in &changed {
                            s.begin(index);
                            did.made += u64::from(s.quick(index, key, false, true).expect("a key the cache knows"));
                        }
                        did.looked += u64::from(b - a);
                    }
                }
                Job::Slots { slots, force, .. } => {
                    for &index in slots {
                        // (Read under the slot's lock, now.)
                        s.begin(index);
                        let mut record = [0u8; 12];
                        self.os.read((START + u64::from(index) * STEP) as usize, &mut record, true);
                        did.made_asked += u64::from(s.quick(index, key_of(&record), *force, true).expect("a key the cache knows"));
                    }
                }
            }
            super::book::tests::fence();
            done[n].store(true, std::sync::atomic::Ordering::Release);
        }
        let undone = round::undone(1, &jobs, &done);
        for kept in undone.works {
            self.left = round::ranges_minus(&self.left, kept.compared);
            for index in kept.asked {
                self.asked.put(index);
            }
            assert!(kept.redo.is_empty());
        }
        did
    }

    /// A pre-round as the harvest worker runs it (`memory`'s `pre_round`):
    /// the spine's write watch of the heap, the sync's early round, and the
    /// parts told seen.
    fn pre_with(&mut self, stop_before: Option<usize>, between: &mut dyn FnMut(usize, &mut Title<'_>)) -> Did {
        let parts = self.spine.pre_watch(&mut self.os, &[(START, START + u64::from(COUNT) * STEP)]);
        if parts.is_empty() {
            // (Nothing dirty: nobody is called. Slots asked by API wait for
            // the next round with dirty parts, or the harvest: their record
            // was written, so their page is dirty, unless a round before
            // took the page and was cut before the slot's job.)
            return Did::default();
        }
        let found = round::record_ranges(START, STEP, COUNT, &parts);
        let did = self.round(found, true, stop_before, between);
        self.spine.early_seen(&parts);
        did
    }

    fn pre(&mut self) -> Did {
        self.pre_with(None, &mut |_, _| {})
    }

    /// A harvest and its sync (the gate): never cut.
    fn gate_with(&mut self, between: &mut dyn FnMut(usize, &mut Title<'_>)) -> Did {
        self.epoch += 1;
        let plan = self.spine.harvest(self.epoch, &mut self.os, &self.ring, &mut self.ring_memory, || false);
        apply(&mut self.mirror, &self.ring_memory, &plan);
        self.ring.lock().unwrap().landed(self.epoch);
        self.spine.landed(self.epoch);
        // (Every part of `seen` is one of `parts`.)
        for s in &plan.seen {
            assert!(plan.parts.iter().any(|p| p.address == s.address && p.mask & s.mask == s.mask), "{s:?} of {:?}", plan.parts);
        }
        let fresh = round::parts_minus(&plan.parts, &plan.seen);
        let found = round::record_ranges(START, STEP, COUNT, &fresh);
        let did = self.round(found, false, None, between);
        assert!(self.left.is_empty(), "a harvest's sync leaves no record for later: {:?}", self.left);
        did
    }

    fn gate(&mut self) -> Did {
        self.gate_with(&mut |_, _| {})
    }

    fn record(&mut self, index: u32) -> u64 {
        let mut record = [0u8; 12];
        self.os.read((START + u64::from(index) * STEP) as usize, &mut record, true);
        key_of(&record)
    }

    /// What a host slot made from `key` holds.
    fn slot_of(&self, key: u64) -> Slot {
        if key == 0 {
            return null_slot(NullKind::VIEW);
        }
        match self.book.table.as_ref().unwrap().find(key, false, 0, |c, _| c).expect("a key the cache knows") {
            Cached::View(slot) => cache_slot(slot),
            Cached::Null(kind) | Cached::Texture(kind) => null_slot(kind),
            // (No made texture views in the model: texture views are off here.)
            Cached::Shown(..) => unreachable!("a made texture view in the model"),
        }
    }

    /// Slot `index` was made from the record it holds now, and shows it.
    fn is_exact(&mut self, index: u32) -> bool {
        let key = self.record(index);
        self.book.made_key(index) == key && self.w.slot(index) == self.slot_of(key)
    }

    /// Every slot was made from the record it holds now and shows what that
    /// record makes; the mirror holds the heap's bytes.
    fn assert_exact(&mut self, what: &str) {
        for index in 0..COUNT {
            let key = self.record(index);
            assert_eq!(self.book.made_key(index), key, "{what}: slot {index} was made from another record");
            assert_eq!(self.w.slot(index), self.slot_of(key), "{what}: slot {index} does not show its record");
        }
        let mut heap = vec![0u8; (TILES * TILE) as usize];
        self.os.read(BASE as usize, &mut heap, true);
        assert!(heap == self.mirror, "{what}: the mirror does not hold the heap's bytes");
    }
}

/// The idea: records written before the submission are made by a pre-round,
/// and the gate's sync has only what was written since. The harvest still
/// sends the heap's bytes up.
#[test]
fn a_pre_round_makes_early_and_the_gate_has_only_the_rest() {
    let mut m = Model::new();
    for k in 0..500u32 {
        m.title().bytes(k * 7, view_key(k % VIEWS));
    }
    let pre = m.pre();
    assert_eq!(pre.made, 500, "{pre:?}");
    assert!(m.is_exact(7 * 499) && m.left.is_empty(), "made before the gate");
    // Written after the pre-round: four records in one part.
    for k in 0..4u32 {
        m.title().bytes(3000 + k, view_key(k));
    }
    let gate = m.gate();
    assert_eq!(gate.made, 4);
    assert!(gate.looked <= 2 * 4096 / STEP, "the gate compares only the part written since the pre-round: {gate:?}");
    m.assert_exact("after the gate");
    // With no pre-round the gate does it all, and ends the same.
    let mut m = Model::new();
    for k in 0..500u32 {
        m.title().bytes(k * 7, view_key(k % VIEWS));
    }
    assert_eq!(m.gate().made, 500);
    m.assert_exact("no pre-round");
}

/// (a) A record written, made by a pre-round, written again before the
/// harvest: the harvest makes it again. A record that did not change is
/// not made twice.
#[test]
fn a_record_rewritten_after_a_pre_round_is_remade_by_the_harvest() {
    let mut m = Model::new();
    m.title().bytes(100, view_key(1));
    m.title().bytes(4000, view_key(2));
    assert_eq!(m.pre().made, 2);
    assert_eq!(m.book.made_key(100), view_key(1));
    m.title().bytes(100, view_key(3));
    // (A second pre-round may take it; here the harvest does.)
    let gate = m.gate();
    assert_eq!((gate.made, m.book.made_key(100), m.book.made_key(4000)), (1, view_key(3), view_key(2)));
    m.assert_exact("rewritten after a pre-round");
    // Rewritten twice with pre-rounds between: each makes what it reads,
    // and data over a view makes the slot null.
    m.title().bytes(100, texture_key(1));
    assert_eq!(m.pre().made, 1);
    m.title().bytes(100, 0);
    assert_eq!(m.pre().made, 1);
    assert_eq!(m.gate().made, 0, "nothing was written since the last pre-round");
    m.assert_exact("pre-rounds only");
}

/// (a) A record rewritten **during** a pre-round: whether the round read it
/// before or after the write, the page is dirty again (the write came after
/// the round's reset), so the record is compared again and ends made from
/// what it holds. Also a write between the reset and the first read.
#[test]
fn a_record_rewritten_during_a_pre_round_is_remade() {
    let mut m = Model::new();
    // Records of the first jobs' ranges and of later ones (grains of 64).
    for index in [0u32, 1, 5, 2000, 2001, 6000] {
        m.title().bytes(index, view_key(1));
    }
    let jobs = std::cell::Cell::new(0);
    let pre = m.pre_with(None, &mut |n, title| {
        jobs.set(n + 1);
        if n == 0 {
            // After the reset, before any record is read.
            title.bytes(1, view_key(9));
        }
        if n == 1 {
            // Slot 5 was compared by job 0 (made from key 1): rewritten
            // now. Slot 6000's job has not run: it will read the new bytes.
            title.bytes(5, view_key(7));
            title.bytes(6000, view_key(8));
        }
    });
    assert!(jobs.get() > 2, "the round had several jobs: {pre:?}");
    assert_eq!(m.book.made_key(1), view_key(9), "read after the write: made from the new record");
    assert_eq!(m.book.made_key(5), view_key(1), "read before the write: made from the old record for now");
    assert_eq!(m.book.made_key(6000), view_key(8));
    assert!(!m.is_exact(5));
    // Their pages are dirty again: the harvest (or a pre-round) remakes.
    let gate = m.gate();
    assert_eq!(gate.made, 1, "only slot 5 differs: {gate:?}");
    m.assert_exact("rewritten during a pre-round");
    // The same with a second pre-round in place of the harvest's own find.
    m.title().bytes(40, view_key(1));
    m.pre_with(None, &mut |n, title| {
        if n == 1 {
            title.bytes(40, view_key(2));
        }
    });
    assert_eq!(m.book.made_key(40), view_key(1));
    assert_eq!(m.pre().made, 1);
    assert!(m.is_exact(40));
    assert_eq!(m.gate().made, 0);
    m.assert_exact("two pre-rounds");
}

/// (b), (e) A harvest asked for while a pre-round runs: the jobs not begun
/// are left, their records stay in `left`, and the harvest's sync compares
/// them with its own finds, though their write watch was reset by the
/// pre-round. Nothing is made twice.
#[test]
fn a_pre_round_cut_short_leaves_the_rest_to_the_harvest() {
    let mut m = Model::new();
    for k in 0..600u32 {
        m.title().bytes(k * 9, view_key(k % VIEWS));
    }
    let pre = m.pre_with(Some(2), &mut |_, _| {});
    assert!(pre.cut > 0 && pre.made > 0 && pre.made < 600, "{pre:?}");
    assert!(!m.left.is_empty());
    // A second pre-round finds nothing dirty (the watch is reset) and is not run: `left` waits.
    assert_eq!(m.pre(), Did::default());
    let gate = m.gate();
    assert_eq!(pre.made + gate.made, 600, "each slot made once: {pre:?} {gate:?}");
    m.assert_exact("cut short");
    // Cut before its first job: nothing is taken, everything is the harvest's.
    for k in 0..50u32 {
        m.title().bytes(k, view_key(63));
        m.title().api(5000 + k, view_key(4));
    }
    let pre = m.pre_with(Some(0), &mut |_, _| {});
    assert_eq!((pre, m.asked.len()), (Did::default(), 50));
    let gate = m.gate();
    assert_eq!((gate.made, gate.made_asked), (50, 50));
    m.assert_exact("cut at once");
    // Cut twice in a row, then a pre-round that is not: it takes what the two left.
    for k in 0..600u32 {
        m.title().bytes(k * 9 + 1, view_key(5));
    }
    let a = m.pre_with(Some(1), &mut |_, _| {});
    m.title().bytes(3, view_key(6));
    let b = m.pre_with(Some(1), &mut |_, _| {});
    assert!(!m.left.is_empty());
    m.title().bytes(4, view_key(6));
    let c = m.pre();
    assert!(m.left.is_empty());
    assert_eq!(a.made + b.made + c.made, 602, "{a:?} {b:?} {c:?}");
    assert_eq!(m.gate().made, 0);
    m.assert_exact("cut twice");
}

/// (c) Slots written by API: taken by a pre-round or by the harvest, never
/// lost between them, and read last (under their lock, after the compare
/// left them out).
#[test]
fn api_asked_slots_are_taken_by_a_pre_round_or_the_harvest_and_never_lost() {
    let mut m = Model::new();
    m.title().api(10, view_key(1));
    m.title().api(4000, view_key(2));
    let pre = m.pre();
    assert_eq!((pre.made_asked, pre.made, m.asked.len()), (2, 0, 0), "made by the slot job; the compare leaves asked slots out");
    // Asked again after the pre-round took the set: the harvest's.
    m.title().api(10, view_key(3));
    let gate = m.gate();
    assert_eq!((gate.made_asked, m.book.made_key(10)), (1, view_key(3)));
    m.assert_exact("by API");
    // The slot jobs of a pre-round that is cut: put back, made by the next round.
    for k in 0..40u32 {
        m.title().api(200 + k, view_key(k));
    }
    // (One compare job for the records' part, then ten slot jobs of four.)
    m.shape = Shape { inline: true, grain: 1 << 16, slots: 4 };
    let pre = m.pre_with(Some(3), &mut |_, _| {});
    assert_eq!((pre.made_asked, m.asked.len()), (8, 32), "{pre:?}");
    assert_eq!(m.gate().made_asked, 32);
    m.assert_exact("slot jobs cut");
    // An API write while a pre-round runs, to a slot whose page the round
    // compares: the compare may make it from what it read; the slot job of
    // the next round reads it again, last.
    m.title().bytes(300, view_key(1));
    m.pre_with(None, &mut |n, title| {
        if n == 0 {
            title.api(300, view_key(2));
            title.api(301, view_key(3));
        }
    });
    assert_eq!(m.asked.len(), 2, "asked after this round took the set: the next round's");
    m.gate();
    m.assert_exact("API during a pre-round");
    // A record copied as bytes and then written by API before the round:
    // the API's wins (the byte compare leaves the slot to the slot job).
    m.title().bytes(700, view_key(5));
    m.title().api(700, view_key(6));
    let pre = m.pre();
    assert_eq!((pre.made, pre.made_asked, m.book.made_key(700)), (0, 1, view_key(6)));
    m.gate();
    m.assert_exact("bytes then API");
}

/// Many frames of the title's writes (bytes and API, clustered and spread),
/// pre-rounds at any point (whole, cut, with writes while they run), writes
/// during the harvest's sync too: after every harvest that follows a moment
/// with no write under way, every slot is exact, and the mirror holds the
/// heap.
#[test]
fn random_frames_with_pre_rounds_end_exact_at_every_gate() {
    let mut seed = 0x2c8b_d3u64;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let mut m = Model::new();
    let (mut pre_made, mut gate_made, mut cuts) = (0u64, 0u64, 0u64);
    for frame in 0..120 {
        m.shape = Shape { inline: true, grain: [16, 64, 256][next(3) as usize], slots: [1, 4, 64][next(3) as usize] };
        let writes = |title: &mut Title<'_>, next: &mut dyn FnMut(u64) -> u64, n: u64| {
            let cluster = next(u64::from(COUNT) - 300) as u32;
            for _ in 0..n {
                let index = if next(4) == 0 { next(u64::from(COUNT)) as u32 } else { cluster + next(300) as u32 };
                let key = match next(8) {
                    0 | 1 => 0,
                    2 => texture_key(next(u64::from(TEXTURES)) as u32),
                    _ => view_key(next(u64::from(VIEWS)) as u32),
                };
                if next(5) == 0 { title.api(index, key) } else { title.bytes(index, key) }
            }
        };
        for _ in 0..next(5) {
            let n = next(200);
            writes(&mut m.title(), &mut next, n);
            // A pre-round: whole, cut at some job, or with writes while it runs.
            let did = match next(4) {
                0 => m.pre(),
                1 => {
                    let at = next(6) as usize;
                    m.pre_with(Some(at), &mut |_, _| {})
                }
                _ => {
                    let at = next(8) as usize;
                    let extra = next(40);
                    let did = m.pre_with(None, &mut |n, title| {
                        if n == at {
                            let (cluster, key) = ((n as u32 * 97) % (COUNT - 64), view_key(n as u32 % VIEWS));
                            for k in 0..extra as u32 {
                                if k % 3 == 0 { title.api(cluster + k, key) } else { title.bytes(cluster + k, key) }
                            }
                        }
                    });
                    did
                }
            };
            pre_made += did.made + did.made_asked;
            cuts += did.cut;
        }
        let n = next(100);
        writes(&mut m.title(), &mut next, n);
        // The submission's harvest. On every third frame the title writes
        // while its sync runs: those are the next harvest's, so that frame
        // is checked after one more.
        let during = frame % 3 == 2;
        let did = m.gate_with(&mut |n, title| {
            if during && n == 0 {
                title.bytes(17, view_key(11));
                title.api(4242, view_key(12));
            }
        });
        gate_made += did.made + did.made_asked;
        if during {
            m.gate();
        }
        m.assert_exact("a frame's gate");
    }
    assert!(pre_made > 1000 && gate_made > 1000 && cuts > 10, "the frames did use both: pre {pre_made}, gate {gate_made}, cut jobs {cuts}");
}
