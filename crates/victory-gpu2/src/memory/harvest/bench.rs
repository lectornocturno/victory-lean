//! Timing of step 4's per-tile work on synthetic tiles (2.8g): run with
//! `cargo test -p victory-gpu2 --release -- --ignored step4_bench --nocapture`.
//! Not a test of behaviour; numbers only.

use super::super::{PAGE, TILE};
use super::{SCATTER_RUN, changed};

/// A tile pair (title now, last sent) with `runs` changed runs of about
/// `run_len` bytes, spread over the tile.
fn pair(seed: u64, runs: usize, run_len: usize) -> (Vec<u8>, Vec<u8>) {
    let mut x = seed | 1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let sent: Vec<u8> = (0..TILE).map(|_| next() as u8).collect();
    let mut now = sent.clone();
    let step = TILE as usize / runs;
    for r in 0..runs {
        let at = r * step + (next() as usize % (step - run_len));
        for b in &mut now[at..at + run_len] {
            *b = b.wrapping_add(1);
        }
    }
    (now, sent)
}

fn time(name: &str, tiles: usize, f: impl Fn(usize)) {
    // Warm, then the best of five passes over `tiles` tiles.
    f(0);
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t = std::time::Instant::now();
        for i in 0..tiles {
            f(i);
        }
        best = best.min(t.elapsed().as_secs_f64() * 1e3);
    }
    println!("step4_bench: {name}: {best:.2} ms for {tiles} tiles ({:.1} us a tile)", best * 1e3 / tiles as f64);
}

#[test]
#[ignore]
fn step4_bench() {
    // The house per frame (run f28-new2, t >= 120 s): ~325 card tiles
    // diffed, ~75k changed runs (~230 a tile), ~160k scatter dwords
    // (~500 a tile), ~66 MB of page copies.
    const CARD: usize = 325;
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = (0..16).map(|s| pair(s as u64 + 7, 230, 7)).collect();
    let title: Vec<u8> = (0..TILE * 16).map(|i| i as u8).collect();
    let mut scratch = vec![0u8; TILE as usize];
    let scratch_cell = std::cell::RefCell::new(&mut scratch);
    // 1. Reading the tile (a plain copy here: `safe::read` is `rep movsb`).
    time("read 64 KiB", CARD, |i| {
        let mut s = scratch_cell.borrow_mut();
        let src = &title[(i % 16) * TILE as usize..][..TILE as usize];
        s.copy_from_slice(src);
        std::hint::black_box(&s[..]);
    });
    // 2. The diff over the whole tile.
    time("changed (whole mask)", CARD, |i| {
        let (now, sent) = &pairs[i % 16];
        std::hint::black_box(changed(now, sent, u16::MAX));
    });
    // 3. Records of the short runs.
    let runs: Vec<Vec<(usize, usize)>> = pairs.iter().map(|(n, s)| changed(n, s, u16::MAX)).collect();
    let mut out = Vec::new();
    let out_cell = std::cell::RefCell::new(&mut out);
    time("tile_records", CARD, |i| {
        let (now, _) = &pairs[i % 16];
        let mut o = out_cell.borrow_mut();
        o.clear();
        super::super::scatter::tile_records(
            0,
            runs[i % 16].iter().filter(|&&(a, b)| b - a <= SCATTER_RUN).map(|&(a, b)| (a as u32, &now[a..b])),
            &mut o,
        );
        std::hint::black_box(o.len());
    });
    // 4. Undo and "last sent" (the old bytes kept, the new put in).
    let mut sents: Vec<Vec<u8>> = pairs.iter().map(|(_, s)| s.clone()).collect();
    let sents_cell = std::cell::RefCell::new(&mut sents);
    time("undo + last sent", CARD, |i| {
        let (now, _) = &pairs[i % 16];
        let mut ss = sents_cell.borrow_mut();
        let sent = &mut ss[i % 16];
        let mut old: Vec<u8> = Vec::new();
        for &(a, b) in &runs[i % 16] {
            old.extend_from_slice(&sent[a..b]);
            sent[a..b].copy_from_slice(&now[a..b]);
        }
        std::hint::black_box(old.len());
    });
    // 5. Plain tiles: 66 MB a frame as 64 KiB copies (into PC memory here;
    // the game's ring is card memory written through the bus).
    let mut ring = vec![0u8; 66 << 20];
    let plain = (66 << 20) / TILE as usize;
    let ring_cell = std::cell::RefCell::new(&mut ring);
    time("plain 64 KiB copies (PC memory)", plain, |i| {
        let mut r = ring_cell.borrow_mut();
        let src = &title[(i % 16) * TILE as usize..][..TILE as usize];
        r[i * TILE as usize..][..TILE as usize].copy_from_slice(src);
    });
    let _ = PAGE;
}
