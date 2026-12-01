//! Tests of step 4's lanes (2.8g): a harvest with helpers sends what the
//! harvest on one thread sends.

use std::sync::Mutex;

use super::super::directory::RegionKind;
use super::super::{PAGE, TILE};
use super::tests::{FakeCard, FakeOs, Mode, all_modes, setup_mode};
use super::{LaneOut, Plan, Ring, SharedRing, Spine};

const BASE: u64 = 0x100_0000;
const TILES: u64 = 48;

struct World {
    s: Spine,
    os: FakeOs,
    ring: Mutex<Ring>,
    mem: Vec<u8>,
    card: FakeCard,
}

fn world(mode: Mode, threads: usize) -> World {
    let (s, mut os, _, _) = setup_mode(mode);
    s.set_threads(threads);
    os.shared = true;
    s.dir.add(BASE, TILES * TILE, RegionKind::Watched).unwrap();
    s.dir.bind_mark(0, TILES);
    // A ring wide enough for every harvest here.
    World { s, os, ring: Mutex::new(Ring::new(64 * TILE)), mem: vec![0; 64 * TILE as usize], card: FakeCard::new() }
}

fn rng(seed: u64) -> impl FnMut() -> u64 {
    let mut x = seed | 1;
    move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    }
}

/// What a plan says, apart from where in the ring its bytes are.
fn shape(p: &Plan) -> (u64, u64, u64, Vec<u64>, Vec<(u64, u16)>, usize) {
    let mut touched = p.touched.clone();
    touched.sort_unstable();
    (p.bytes, p.tiles, p.diffed, touched, p.parts.iter().map(|t| (t.address, t.mask)).collect(), p.runs.len())
}

/// Six harvests of plain and card tiles, title writes and card writes, the
/// same in two worlds: one thread, and four (two lanes). The mirror, the
/// compare's reference and every plan's shape come out the same.
#[test]
fn lanes_send_what_one_thread_sends() {
    all_modes(|mode| {
        let mut a = world(mode, 1);
        let mut b = world(mode, 4);
        let mut next = rng(0x5eed);
        for epoch in 1..=8u64 {
            // Title writes: a few bytes in some tiles, whole pages in others.
            for _ in 0..40 {
                let t = next() % TILES;
                let at = BASE + t * TILE + (next() % (TILE - 512));
                let len = 1 + next() % 300;
                let v = vec![(next() & 0xff) as u8; len as usize];
                a.os.write(at, &v);
                b.os.write(at, &v);
            }
            // Card tiles from the second harvest on: 0..12.
            if epoch == 2 {
                for w in [&a, &b] {
                    w.s.card_writes(BASE, 12 * TILE);
                }
            }
            // The card writes into some card tiles' mirror bytes.
            if epoch > 3 {
                for _ in 0..6 {
                    let at = (next() % (12 * TILE)) as usize;
                    let v = (next() & 0xff) as u8;
                    a.card.mirror[at] = v;
                    b.card.mirror[at] = v;
                }
            }
            let pa = a.s.harvest(epoch, &mut a.os, &a.ring, &mut a.mem, || false);
            let pb = b.s.harvest(epoch, &mut b.os, &b.ring, &mut b.mem, || false);
            assert_eq!(shape(&pa), shape(&pb), "epoch {epoch}, {mode:?}");
            a.card.apply(&a.mem, &pa);
            b.card.apply(&b.mem, &pb);
            assert!(a.card.mirror == b.card.mirror, "the mirrors differ after epoch {epoch}, {mode:?}");
            assert!(a.card.twin == b.card.twin, "the references differ after epoch {epoch}, {mode:?}");
            for w in [&a, &b] {
                w.ring.lock().unwrap().landed(epoch);
                w.s.landed(epoch);
            }
        }
        // Plain tiles reached the mirror as the title has them.
        for t in 12..TILES {
            let title = a.os.mem.get(&(BASE + t * TILE)).cloned().unwrap_or_else(|| vec![0; TILE as usize]);
            assert!(b.card.mirror[(t * TILE) as usize..((t + 1) * TILE) as usize] == title[..], "tile {t}, {mode:?}");
        }
    });
}

/// A ring too small for one harvest, with lanes: `room` is asked once and
/// stays "full"; what did not fit is forced and goes at the next harvests;
/// in the end the mirror holds every tile as the title has it.
#[test]
fn a_full_ring_with_lanes_is_asked_once_and_the_rest_follows() {
    let (s, mut os, _, _) = setup_mode(Mode { scatter: false, compare: false });
    s.set_threads(5);
    os.shared = true;
    s.dir.add(BASE, 32 * TILE, RegionKind::Watched).unwrap();
    s.dir.bind_mark(0, 32);
    let ring = Mutex::new(Ring::new(4 * TILE));
    let mut mem = vec![0u8; 4 * TILE as usize];
    let mut card = FakeCard::new();
    for t in 0..32 {
        os.write(BASE + t * TILE, &vec![t as u8 + 1; TILE as usize]);
    }
    let mut epoch = 0;
    let mut asked_total = 0;
    while epoch < 20 {
        epoch += 1;
        let asked = std::sync::atomic::AtomicU32::new(0);
        let p = s.harvest(epoch, &mut os, &ring, &mut mem, || {
            asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            false
        });
        let n = asked.load(std::sync::atomic::Ordering::Relaxed);
        assert!(n <= 1, "asked {n} times in one harvest");
        asked_total += n;
        assert!(p.bytes <= 4 * TILE);
        card.apply(&mem, &p);
        ring.lock().unwrap().landed(epoch);
        s.landed(epoch);
        if p.copies.is_empty() {
            break;
        }
    }
    assert!(asked_total >= 1, "the ring was full at least once");
    for t in 0..32u64 {
        assert!(card.mirror[(t * TILE) as usize..((t + 1) * TILE) as usize].iter().all(|&b| b == t as u8 + 1), "tile {t}");
    }
}

/// A lane that finds a tile has become a card tile since the split hands it
/// back to the worker untouched (no copy, no ring room taken).
#[test]
fn a_lane_hands_back_a_tile_that_became_a_card_tile() {
    let (s, mut os, _, _) = setup_mode(Mode { scatter: true, compare: false });
    os.shared = true;
    s.dir.add(BASE, 2 * TILE, RegionKind::Watched).unwrap();
    s.dir.bind_mark(0, 2);
    os.write(BASE + TILE, &[9; 16]);
    s.card_writes(BASE + TILE, TILE);
    let ring = Mutex::new(Ring::new(4 * TILE));
    let mut mem = vec![0u8; 4 * TILE as usize];
    let shared = SharedRing { ptr: mem.as_mut_ptr() as usize, len: mem.len() as u64 };
    let room = Mutex::new(|| false);
    let mut out = LaneOut::default();
    s.plain_tile(BASE + TILE, 1, false, None, &os, &shared, &ring, &room, &mut out);
    assert_eq!(out.late, vec![(BASE + TILE, 1)]);
    assert!(out.copies.is_empty() && out.bytes == 0 && out.tiles == 0 && out.touched.is_empty());
    assert_eq!(ring.lock().unwrap().used(), 0);
    // A plain tile: one piece for its dirty part.
    s.plain_tile(BASE, 1, false, None, &os, &shared, &ring, &room, &mut out);
    assert_eq!((out.copies.len(), out.bytes, out.tiles), (1, PAGE, 1));
}

/// What `before_forced` forces (the readback list's resends, joined there
/// with helpers) is taken by the same harvest's step 3: the tile goes up
/// whole in this harvest, not the next.
#[test]
fn a_force_made_before_step_3_is_this_harvests() {
    let (s, mut os, _, _) = setup_mode(Mode { scatter: false, compare: false });
    s.dir.add(BASE, 2 * TILE, RegionKind::Watched).unwrap();
    s.dir.bind_mark(0, 2);
    os.write(BASE + TILE, &[3; TILE as usize]);
    let ring = Mutex::new(Ring::new(8 * TILE));
    let mut mem = vec![0u8; 8 * TILE as usize];
    let p = s.harvest_beside(1, &mut os, &ring, &mut mem, || false, || s.force(BASE, TILE, super::super::instr::Src::NotOk), |_| {});
    assert_eq!(p.whole_forced, 1, "the force before step 3 is taken now");
    assert_eq!(p.bytes, 2 * TILE, "the forced tile whole and the written one");
}
