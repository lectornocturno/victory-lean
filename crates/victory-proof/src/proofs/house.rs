//! A house-shaped load on the memory spine's sync path (session 2.8b): many card-written tiles
//! spread over the mirror's 1 GiB windows as the house run showed them (windows 0, 1, 2, 4 and three
//! above 50 GiB), rewritten by the "title" in scattered small runs at every harvest while card
//! stores to other bytes of the same tiles are in flight (the proof's own lists, submitted without
//! a wait just before a harvest is asked for: they sit on the queue ahead of that harvest's sync
//! list, and one wait covers both), about 25-31 harvests a "frame". Checks
//! the mirror's contents exactly at the end and prints, per frame, the sync copies, the scatter
//! records and windows, the card time of the copies and of the scatter pass, and the harvest
//! worker's time. Synthetic memory only, no title data. Opt-in (`--only house`), alone in its
//! process.
//!
//! The mode is the game's switch: `VICTORY_SCATTER=0` is one copy a run (two frames
//! only by default: every run is a host call), `1` the scatter pass by table windows, `root` by
//! root windows. The proof says which ran.
//!
//! The load (each can be set by an environment variable; the defaults are the brief's):
//! - `VICTORY_HOUSE_TILES` (10000): card-written tiles, shared evenly among the seven windows.
//! - `VICTORY_HOUSE_FRAMES` (60; 2 with copies): frames of 25-31 harvests.
//! - `VICTORY_HOUSE_REWRITE` (`1000-3000`): tiles the title rewrites before each harvest. Nine in
//!   ten get 100-200 runs, one in ten 1,500-2,500 (about 335 a tile, 670k a harvest: the house run's
//!   largest plans were 770k copies). Runs: 80% of 1-4 bytes, 15% of 5-16, 4% of 17-64, about 1% of
//!   65-256.
//! - `VICTORY_HOUSE_LONG` (200): runs of over 256 bytes per million runs (they stay copies).
//!   shortcut: not the house run's share (ledger). The
//!   house run had about 4,000 per million at a twentieth of this load's runs a frame; at that
//!   share this load alone would make about 75,000 copies a frame, so the default is set for about
//!   4,000 a frame and the share is printed.
//!
//! - `VICTORY_HOUSE_READBACK` (on with `VICTORY_COMPARE=1`, else off; `1`/`0` says otherwise): the
//!   card stores' tiles, and `VICTORY_HOUSE_DECLARED` (420) more whole tiles before each harvest,
//!   are handed over as written ranges, as the line does at a send (the house run: about 27 MB and
//!   420 tiles a harvest). The harvests then read them back (the card-side compare, or whole
//!   ranges) and the proof lands the entries: the card's bytes reach title memory, which is
//!   checked at the end. The frame lines then print `compare_ms`, `compare_mb`, `readback_mb`,
//!   `compare_blocks_found` and the compared tiles. With `VICTORY_COMPARE=1` the proof **fails**
//!   when fewer tiles are compared than it handed over (a tile with no ready slot of the
//!   reference is read back whole without a word, and everything else here passes all the same).
//!
//! Exactness: the first two bytes of every 16 are the card's (the proof's own lists store them
//! into the mirror, twice a frame on some hundreds of tiles; without written ranges handed over
//! they never land, so "last sent" never learns them; with them they land, and title memory is
//! checked too), every other byte is the title's. A run sent with one byte too many, a record
//! with a wrong mask or a store in the wrong window shows as a difference at the end: every byte
//! of every tile is compared with title memory, the card's bytes laid over it.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use victory_gpu2::budget::{Counter, total};
use victory_gpu2::memory::card::{self, Card};
use victory_gpu2::memory::{
    card_writes, compare_state, harvested, landed, locate, make_resident, narrow, readback, readback_done, request_harvest, take_harvest,
    title_memory_allocated, title_memory_freed,
};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::Win32::System::Memory::*;

use super::{LIMIT, Options, Rng, copy_out, median, pattern};
use crate::Report;
use crate::gpu::{Gpu, R};

const TILE: usize = 64 * 1024;
const GIB: u64 = 1 << 30;
const WRITE_WATCH: u32 = 0x0020_0000;
/// The 1 GiB mirror windows that hold the tiles (the house run: 0, 1, 2, 4, 51, 58, 59, 60).
const WINDOWS: [u64; 7] = [0, 1, 2, 4, 51, 58, 60];
/// Of every 16 bytes of a tile, the first this many are the card's.
const CARD_BYTES: usize = 2;
/// Our own passes' card budget a frame, ms.
const CARD_BUDGET_MS: f64 = 3.0;
/// The bar on sync copies a frame.
const COPIES_BAR: u64 = 10_000;

struct Load {
    tiles: usize,
    frames: u32,
    rewrite: (u64, u64),
    long_per_million: u64,
}

struct Region {
    /// Title address, mirror offset, tiles.
    at: usize,
    mirror: u64,
    tiles: usize,
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("house");
    if let Err(e) = house(gpu, &mut r) {
        r.check("house", false, e);
    }
    if let Some(e) = gpu.removed() {
        r.check("house", false, format!("device removed: {e}"));
    }
    r
}

/// Write-watched title memory, told to the spine and bound.
fn watched(bytes: usize) -> R<usize> {
    // SAFETY: a fresh allocation.
    let p = unsafe { VirtualAlloc(None, bytes, MEM_RESERVE | MEM_COMMIT | VIRTUAL_ALLOCATION_TYPE(WRITE_WATCH), PAGE_READWRITE) };
    if p.is_null() {
        return Err(format!("VirtualAlloc (write watch) of {bytes:#x} bytes failed"));
    }
    title_memory_allocated(p as usize, bytes);
    if !make_resident(p as u64, bytes as u64) {
        return Err(format!("make_resident refused {bytes:#x} bytes (the mirror's room?)"));
    }
    Ok(p as usize)
}

fn offset(at: usize, len: usize) -> R<u64> {
    locate(at as u64, len as u64).map(|m| m.offset).ok_or_else(|| format!("{at:#x}+{len:#x} is not mirrored"))
}

/// One harvest: waited for, its card work run and landed.
fn cycle(gpu: &Gpu) -> R<()> {
    let e = request_harvest();
    let start = Instant::now();
    while !harvested(e) {
        if start.elapsed() > Duration::from_secs(120) {
            return Err("harvest not done in 120 s".into());
        }
        std::thread::sleep(Duration::from_micros(50));
    }
    let h = take_harvest(e).ok_or("harvest not handed over")?;
    gpu.execute(&h.work.host);
    gpu.wait(LIMIT)?;
    // As the line: the harvest's readback entries land, then `landed`, then they go.
    for &(i, through) in &h.readbacks {
        readback::land(i, through);
    }
    landed(e);
    for &(i, _) in &h.readbacks {
        readback_done(i);
    }
    drop(h);
    Ok(())
}

/// Moves the directory's cursor to mirror offset `target`: a bound probe tile tells where it is,
/// then regions over reserved address space (no memory, never bound) take the bytes between. They
/// are told freed at once (their mirror range stays taken), so that harvests do not walk them; the
/// address space is kept, or the next reservation could come back at the same address and take
/// the same mirror range again.
fn advance_to(target: u64) -> R<()> {
    let probe = watched(TILE)?;
    let cursor = offset(probe, TILE)? + TILE as u64;
    if cursor > target || !(target - cursor).is_multiple_of(TILE as u64) {
        return Err(format!("the mirror's cursor is at {cursor:#x}, past or off {target:#x}"));
    }
    let mut left = target - cursor;
    while left > 0 {
        let n = left.min(GIB) as usize;
        // SAFETY: address space only.
        let p = unsafe { VirtualAlloc(None, n, MEM_RESERVE, PAGE_NOACCESS) };
        if p.is_null() {
            return Err(format!("VirtualAlloc (reserve) of {n:#x} bytes failed"));
        }
        title_memory_allocated(p as usize, n);
        title_memory_freed(p as usize, n);
        left -= n as u64;
    }
    Ok(())
}

/// The title's bytes of a tile from `from`: `len` bytes changed (never the card's), in place.
///
/// # Safety
/// `[tile + from, tile + from + len)` is inside committed memory of the proof.
unsafe fn store_run(tile: usize, from: usize, len: usize, rng: &mut Rng) {
    let v = rng.next();
    for (k, o) in (from..from + len).enumerate() {
        if o % 16 >= CARD_BYTES {
            // A value that differs from the one there.
            let d = (v >> (8 * (k % 8))) as u8 | 1;
            // SAFETY: the caller's.
            unsafe {
                let p = (tile + o) as *mut u8;
                p.write_volatile(p.read_volatile() ^ d);
            }
        }
    }
}

/// A run's length: mostly at most 4 bytes; `long_per_million` of them over 256.
fn run_len(rng: &mut Rng, long_per_million: u64) -> usize {
    if rng.below(1_000_000) < long_per_million {
        return 257 + rng.below(1800) as usize;
    }
    (match rng.below(1000) {
        0..800 => 1 + rng.below(4),
        800..950 => 5 + rng.below(12),
        950..990 => 17 + rng.below(48),
        _ => 65 + rng.below(192),
    }) as usize
}

/// The proof's own card stores: `tiles` tiles, `spots` two-byte stores each, into the mirror only.
/// Submitted and **not waited for**: they are in flight when the next harvest's sync list is
/// recorded and sent behind them (a sync list that did not order itself after earlier card work
/// would lose them or its own stores). The upload buffer they read is returned: keep it until
/// the wait of the `cycle` that follows.
fn card_stores(
    gpu: &Gpu,
    card: &Card,
    regions: &[Region],
    rng: &mut Rng,
    tiles: usize,
    spots: usize,
    model: &mut HashMap<u64, [u8; 2]>,
    hand: Option<&mut HashSet<u64>>,
) -> R<ID3D12Resource> {
    // One store a place in a list (a place drawn twice keeps the last value).
    let mut drawn: HashMap<u64, u32> = HashMap::new();
    for _ in 0..tiles {
        let g = &regions[rng.below(regions.len() as u64) as usize];
        let tile = g.mirror + rng.below(g.tiles as u64) * TILE as u64;
        for _ in 0..spots {
            drawn.insert(tile + rng.below((TILE / 16) as u64) * 16, rng.next() as u32 & 0xFFFF);
        }
    }
    let places: Vec<(u64, u32)> = drawn.into_iter().collect();
    for &(m, v) in &places {
        model.insert(m, [v as u8, (v >> 8) as u8]);
    }
    if let Some(handed) = hand {
        // The stores' tiles as written ranges (whole tiles), handed at the send (and noted:
        // the next harvest must compare every one of them when the compare is asked for).
        let mut tiles: Vec<u64> = places.iter().filter_map(|&(m, _)| title_of(regions, m / TILE as u64 * TILE as u64)).collect();
        tiles.sort_unstable();
        tiles.dedup();
        handed.extend(tiles.iter().copied());
        narrow::handed([std::sync::Arc::new(tiles.into_iter().map(|t| (t, TILE as u64)).collect::<Vec<_>>())]);
    }
    let data: Vec<u32> = places.iter().map(|p| p.1).collect();
    let up = gpu.upload(&data)?;
    gpu.submit(|l| {
        for (k, &(m, _)) in places.iter().enumerate() {
            // SAFETY: live resources, in range (from a common-state buffer: promoted).
            unsafe { l.CopyBufferRegion(card.mirror(), m, &up, 4 * k as u64, CARD_BYTES as u64) };
        }
        Ok(())
    })?;
    Ok(up)
}

/// The title address of mirror offset `mirror`.
fn title_of(regions: &[Region], mirror: u64) -> Option<u64> {
    regions.iter().find(|g| mirror >= g.mirror && mirror < g.mirror + (g.tiles * TILE) as u64).map(|g| g.at as u64 + (mirror - g.mirror))
}

/// Compares every byte of every tile with title memory, the card's bytes laid over it. The
/// differing bytes and the first one.
fn audit(gpu: &Gpu, card: &Card, regions: &[Region], model: &HashMap<u64, [u8; 2]>) -> R<(u64, String)> {
    const CHUNK: usize = 256 * TILE;
    let (mut bad, mut first) = (0u64, String::new());
    for g in regions {
        let bytes = g.tiles * TILE;
        let mut done = 0;
        while done < bytes {
            let n = CHUNK.min(bytes - done);
            let got = copy_out(gpu, card.mirror(), g.mirror + done as u64, n / 4)?;
            // SAFETY: `n` bytes of dwords just read.
            let got = unsafe { std::slice::from_raw_parts(got.as_ptr().cast::<u8>(), n) };
            // SAFETY: inside the region's committed memory; nothing writes it now.
            let title = unsafe { std::slice::from_raw_parts((g.at + done) as *const u8, n) };
            if got != title {
                for i in 0..n {
                    let m = g.mirror + (done + i) as u64;
                    let want = if (done + i) % 16 < CARD_BYTES {
                        model.get(&(m / 16 * 16)).map_or(title[i], |c| c[(done + i) % 16])
                    } else {
                        title[i]
                    };
                    if got[i] != want {
                        bad += 1;
                        if first.is_empty() {
                            first = format!(
                                "first at mirror {m:#x} (window {}, tile {} of its region, byte {:#x} of the tile, {}): got {:#04x} want {:#04x}",
                                m / GIB,
                                (done + i) / TILE,
                                (done + i) % TILE,
                                if (done + i) % 16 < CARD_BYTES { "the card's" } else { "the title's" },
                                got[i],
                                want
                            );
                        }
                    }
                }
            }
            done += n;
        }
    }
    Ok((bad, first))
}

/// The counters a frame line is made of.
fn counters() -> [u64; 18] {
    [
        total(Counter::SyncCopies),
        total(Counter::ScatterRecords),
        total(Counter::ScatterWindows),
        total(Counter::PageCopyNs),
        total(Counter::ScatterNs),
        total(Counter::HarvestNs),
        total(Counter::Harvests),
        total(Counter::SyncDrainNs),
        total(Counter::ReadbackCardNs),
        total(Counter::CompareNs),
        total(Counter::CompareBytes),
        total(Counter::ReadbackBytes),
        total(Counter::CompareBlocksFound),
        total(Counter::CompareTiles),
        total(Counter::CompareTilesAgain),
        total(Counter::CompareOverflows),
        total(Counter::CompareBlocksOverflowed),
        total(Counter::FindPasses),
    ]
}

fn house(gpu: &Gpu, r: &mut Report) -> R<()> {
    // (Asked in any spelling: a value the core does not know leaves the pass off, and fails here.)
    let asked = Card::scatter_asked();
    let load = {
        let rewrite = std::env::var("VICTORY_HOUSE_REWRITE")
            .ok()
            .and_then(|v| v.split_once('-').and_then(|(a, b)| Some((a.trim().parse().ok()?, b.trim().parse().ok()?))))
            .filter(|&(a, b): &(u64, u64)| a >= 1 && b >= a)
            .unwrap_or((1000, 3000));
        Load {
            tiles: env_u64("VICTORY_HOUSE_TILES").unwrap_or(10_000).max(WINDOWS.len() as u64) as usize,
            frames: env_u64("VICTORY_HOUSE_FRAMES").unwrap_or(if asked { 60 } else { 2 }) as u32,
            rewrite,
            long_per_million: env_u64("VICTORY_HOUSE_LONG").unwrap_or(200),
        }
    };
    let per_window = load.tiles.div_ceil(WINDOWS.len());
    let room = ((per_window * WINDOWS.len() * TILE) as u64 + (64 << 20)).max(1 << 30);
    let card = card::init(&gpu.dev, &gpu.queue, room)?;
    let config = std::env::var("VKD3D_CONFIG").unwrap_or_else(|_| "(not set)".into());
    r.say(format!(
        "info mode: {} (VICTORY_SCATTER={}); VKD3D_CONFIG={config}",
        card.sync_mode(),
        std::env::var("VICTORY_SCATTER").unwrap_or_else(|_| "(not set)".into())
    ));
    r.check(
        "mode: the scatter pass runs when VICTORY_SCATTER asks for it (any value but empty or 0)",
        !asked || card.sync_mode() != "copies",
        format!("{} (VICTORY_SCATTER={:?})", card.sync_mode(), std::env::var("VICTORY_SCATTER").unwrap_or_default()),
    );
    // How card results come back, and whether this proof hands written ranges over.
    let compare_asked = Card::compare_asked();
    let hand = match std::env::var("VICTORY_HOUSE_READBACK").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => compare_asked,
    };
    let declared = env_u64("VICTORY_HOUSE_DECLARED").unwrap_or(420);
    r.say(format!(
        "info readback mode: {} (VICTORY_COMPARE={}); written ranges handed over: {}",
        card.readback_mode(),
        std::env::var("VICTORY_COMPARE").unwrap_or_else(|_| "(not set)".into()),
        if hand { format!("the card stores' tiles and {declared} more tiles a harvest; the entries land") } else { "none (no readback, no landing)".into() }
    ));
    r.check(
        "mode: the card-side compare runs when VICTORY_COMPARE=1",
        !compare_asked || card.readback_mode() == "compare",
        format!("{} (compare_fallbacks {})", card.readback_mode(), total(Counter::CompareFallbacks)),
    );
    r.say(format!(
        "info load: {} tiles ({per_window} in each of windows {WINDOWS:?}), {} frames of 25-31 harvests, {}-{} tiles rewritten a harvest, {} runs per million over 256 bytes{}",
        per_window * WINDOWS.len(),
        load.frames,
        load.rewrite.0,
        load.rewrite.1,
        load.long_per_million,
        if asked { "" } else { " (copies: 2 frames unless VICTORY_HOUSE_FRAMES says more)" },
    ));

    // The regions: each told to be card-written before its first harvest, so its tiles go up
    // whole once, as "last sent" (a window's worth at a time: it fits the ring).
    let mut regions = Vec::new();
    for (i, &w) in WINDOWS.iter().enumerate() {
        if w != 0 {
            advance_to(w * GIB)?;
        }
        let len = per_window * TILE;
        let at = watched(len)?;
        let mirror = offset(at, len)?;
        if w != 0 && mirror != w * GIB {
            return Err(format!("window {w}: placed at mirror {mirror:#x} (a filler region was refused?)"));
        }
        card_writes(at as u64, len as u64);
        for k in 0..(len / 4) as u32 {
            // SAFETY: inside the fresh allocation.
            unsafe { ((at + 4 * k as usize) as *mut u32).write(pattern(0x61 + i as u32, k)) };
        }
        cycle(gpu)?;
        regions.push(Region { at, mirror, tiles: per_window });
        r.say(format!("info region {i}: mirror [{mirror:#x}, {:#x}), window {}", mirror + len as u64, mirror / GIB));
    }
    // Whatever a full ring put back.
    for _ in 0..20 {
        let before = total(Counter::PageCopyBytes);
        cycle(gpu)?;
        if total(Counter::PageCopyBytes) == before {
            break;
        }
    }
    let mut model: HashMap<u64, [u8; 2]> = HashMap::new();
    let (bad, first) = audit(gpu, card, &regions, &model)?;
    r.check("setup: every tile's bytes are in the mirror", bad == 0, if bad == 0 { format!("{} MiB compared", (per_window * WINDOWS.len() * TILE) >> 20) } else { format!("{bad} bytes differ; {first}") });

    let mut rng = Rng::new(0x5EED_2B8B_0000_0001);
    let (mut worst_copies, mut card_ms, mut drain_ms, mut over) = (0u64, Vec::new(), Vec::new(), 0u32);
    // The upload buffers of card stores in flight (until the next cycle's wait).
    let mut in_flight: Vec<ID3D12Resource> = Vec::new();
    let (mut runs_total, mut long_total) = (0u64, 0u64);
    // With the compare asked for, what was handed over must really be compared (a tile whose
    // slot of the reference is not ready, or that has none, is silently read back whole, and the
    // landing and the audit pass all the same): the tiles handed over before each harvest
    // (a tile once a harvest, as the compare counts them), the tiles the compares looked at,
    // and the frames in which no compare ran.
    let compares = compare_asked && card.readback_mode() == "compare";
    let mut handed: HashSet<u64> = HashSet::new();
    let (mut handed_tiles, mut frames_not_compared) = (0u64, 0u32);
    let compared_before = total(Counter::CompareTiles);
    let noref_before = victory_gpu2::memory::compare_noref_bytes();
    let started = Instant::now();
    for frame in 0..load.frames {
        let before = counters();
        let frame_started = Instant::now();
        let (mut runs, mut long) = (0u64, 0u64);
        in_flight.push(card_stores(gpu, card, &regions, &mut rng, 300, 8, &mut model, hand.then_some(&mut handed))?);
        let harvests = 25 + rng.below(7);
        for h in 0..harvests {
            let tiles = load.rewrite.0 + rng.below(load.rewrite.1 - load.rewrite.0 + 1);
            for _ in 0..tiles {
                let g = &regions[rng.below(regions.len() as u64) as usize];
                let tile = g.at + rng.below(g.tiles as u64) as usize * TILE;
                let n = if rng.below(10) == 0 { 1500 + rng.below(1001) } else { 100 + rng.below(101) };
                for _ in 0..n {
                    let len = run_len(&mut rng, load.long_per_million);
                    let from = rng.below((TILE - len + 1) as u64) as usize;
                    // SAFETY: inside the tile.
                    unsafe { store_run(tile, from, len, &mut rng) };
                    long += u64::from(len > 256);
                }
                runs += n;
            }
            // Twice more a frame, right before the harvest is asked for.
            if h == harvests / 3 || h == 2 * harvests / 3 {
                in_flight.push(card_stores(gpu, card, &regions, &mut rng, 100, 8, &mut model, hand.then_some(&mut handed))?);
            }
            if hand && declared > 0 {
                // Declared and (mostly) not written by the card: whole tiles, as whole views are.
                let mut tiles: Vec<u64> = (0..declared)
                    .map(|_| {
                        let g = &regions[rng.below(regions.len() as u64) as usize];
                        (g.at + rng.below(g.tiles as u64) as usize * TILE) as u64
                    })
                    .collect();
                tiles.sort_unstable();
                tiles.dedup();
                handed.extend(tiles.iter().copied());
                narrow::handed([std::sync::Arc::new(tiles.into_iter().map(|t| (t, TILE as u64)).collect::<Vec<_>>())]);
            }
            // This harvest takes everything handed over since the last one.
            handed_tiles += handed.len() as u64;
            handed.clear();
            cycle(gpu)?;
            in_flight.clear();
        }
        let now = counters();
        let d: [u64; 18] = std::array::from_fn(|i| now[i] - before[i]);
        // (A frame hands tiles over before every harvest: with the compare on, some are compared.)
        frames_not_compared += u32::from(compares && hand && (d[13] == 0 || d[10] == 0));
        // Our own passes: page copies (from after the sync list's opening barrier), the scatter
        // pass, and with written ranges handed over the compare and the readback copies (the
        // compare's out buffer and the whole ranges, to staging). The drain before the opening
        // barrier is printed beside them: here it is the proof's own card stores.
        let (page_ms, scatter_ms, drain, readback_ms) = (d[3] as f64 / 1e6, d[4] as f64 / 1e6, d[7] as f64 / 1e6, d[8] as f64 / 1e6);
        let compare_ms = d[9] as f64 / 1e6;
        let own = page_ms + scatter_ms + readback_ms + compare_ms;
        worst_copies = worst_copies.max(d[0]);
        card_ms.push(own);
        drain_ms.push(drain);
        over += u32::from(own > CARD_BUDGET_MS);
        runs_total += runs;
        long_total += long;
        r.say(format!(
            "info frame {frame}: harvests {} sync_copies {} scatter_records {} scatter_windows {} page_copy_ms {page_ms:.2} scatter_ms {scatter_ms:.2} readback_card_ms {readback_ms:.2} card_ms {own:.2} (of {CARD_BUDGET_MS:.2}) sync_drain_ms {drain:.2} harvest_ms_per_harvest {:.2} | title runs stored {runs} (over 256 bytes: {long}) wall_s {:.1}",
            d[6],
            d[0],
            d[1],
            d[2],
            d[5] as f64 / 1e6 / d[6].max(1) as f64,
            frame_started.elapsed().as_secs_f64(),
        ));
        if hand {
            r.say(format!(
                "info frame {frame}: readback: compare_ms {compare_ms:.2} compare_mb {:.1} compare_tiles {} compare_tiles_again {} compare_blocks_found {} compare_blocks_overflowed {} compare_overflows {} find_passes {} readback_mb {:.2} readback_card_ms {readback_ms:.2}",
                d[10] as f64 / 1e6,
                d[13],
                d[14],
                d[12],
                d[16],
                d[15],
                d[17],
                d[11] as f64 / 1e6,
            ));
        }
        if let Some(e) = gpu.removed() {
            return Err(format!("device removed in frame {frame}: {e}"));
        }
    }
    // Whatever a full ring put back, then every byte.
    for _ in 0..20 {
        let before = (total(Counter::PageCopyBytes), total(Counter::ScatterRecords));
        cycle(gpu)?;
        if (total(Counter::PageCopyBytes), total(Counter::ScatterRecords)) == before {
            break;
        }
    }
    r.say(format!(
        "info totals: {} frames in {:.0} s; title runs stored {runs_total}, {long_total} of them over 256 bytes ({:.0} per million); card places stored {}; scatter_fallbacks {}",
        load.frames,
        started.elapsed().as_secs_f64(),
        long_total as f64 * 1e6 / runs_total.max(1) as f64,
        model.len(),
        total(Counter::ScatterFallbacks),
    ));
    if hand {
        // What is still handed over is read back and lands (two harvests: one takes it, and
        // its entries land in its own cycle).
        for _ in 0..3 {
            cycle(gpu)?;
        }
        // Every card place is in title memory now.
        let (mut missing, mut first) = (0u64, String::new());
        for (&m, want) in &model {
            let Some(t) = title_of(&regions, m) else { continue };
            // SAFETY: inside a region's committed memory; nothing writes it now.
            let got = unsafe { [(t as *const u8).read_volatile(), ((t + 1) as *const u8).read_volatile()] };
            if got != *want {
                missing += 1;
                if first.is_empty() {
                    first = format!("first: mirror {m:#x} (window {}): title memory holds {got:02x?}, the card stored {want:02x?}", m / GIB);
                }
            }
        }
        r.check(
            "landed: every place the card stored is in title memory (the harvests' readback, landed)",
            missing == 0,
            if missing == 0 { format!("{} places ({})", model.len(), card.readback_mode()) } else { format!("{missing} of {} places missing; {first}", model.len()) },
        );
        r.say(format!(
            "info readback totals: compare_overflows {} compare_blocks_overflowed {} compare_fallbacks {} find_passes {} readback_stored_mb {:.2}",
            total(Counter::CompareOverflows),
            total(Counter::CompareBlocksOverflowed),
            total(Counter::CompareFallbacks),
            total(Counter::FindPasses),
            total(Counter::ReadbackStoredBytes) as f64 / 1e6
        ));
    }
    if compare_asked {
        // The compare was asked for: it must have compared what was handed over, not fallen
        // back to whole ranges tile by tile. Every tile here is a card tile sent whole in the
        // setup, so each has a ready slot of the reference unless the reference is too small
        // for the load, or slots lost their readiness: either way fewer tiles are compared
        // than handed over, and this fails. (A tile carried for want of room, or after an
        // overflow, is compared again at a later harvest: more compares, never fewer; the
        // three harvests above took what was still carried.)
        let compared = total(Counter::CompareTiles) - compared_before;
        // Counts alone can hide a tile read back whole behind a tile compared again after a
        // carry (2.8d review): no byte of a handed-over range may have gone the whole road.
        let noref = victory_gpu2::memory::compare_noref_bytes() - noref_before;
        let (used, slots, no_room) = compare_state().unwrap_or((0, 0, 0));
        r.say(format!(
            "info reference: {used} of {slots} slots taken, {no_room} whole sends found it full (the load has {} tiles){}",
            per_window * WINDOWS.len(),
            if no_room != 0 { ": TILES WITH NO SLOT ARE READ BACK WHOLE (VICTORY_REF_MB is too small for VICTORY_HOUSE_TILES)" } else { "" }
        ));
        r.check(
            "compared: with VICTORY_COMPARE=1, every tile handed over is compared on the card (none silently read back whole)",
            compares && compared >= handed_tiles && frames_not_compared == 0 && noref == 0,
            format!(
                "{noref} bytes read back whole for want of a ready slot; {compared} tile compares for {handed_tiles} tiles handed over (a tile once a harvest that names it; a compare not recorded for want of staging room or of a list shows here too); {frames_not_compared} of {} frames with no compare; reference {used}/{slots} slots, {no_room} whole sends with no room; mode {}",
                load.frames,
                card.readback_mode()
            ),
        );
    }
    let (bad, first) = audit(gpu, card, &regions, &model)?;
    r.check(
        "exact: every byte of every tile in the mirror is the title's, with the card's bytes kept",
        bad == 0,
        if bad == 0 { format!("{} MiB compared, {} card places", (per_window * WINDOWS.len() * TILE) >> 20, model.len()) } else { format!("{bad} bytes differ; {first}") },
    );
    r.check(&format!("sync copies a frame under {COPIES_BAR}"), worst_copies < COPIES_BAR, format!("worst frame {worst_copies}"));
    let worst = card_ms.iter().copied().fold(0.0, f64::max);
    let mid = if card_ms.is_empty() { 0.0 } else { median(&mut card_ms) };
    let mid_drain = if drain_ms.is_empty() { 0.0 } else { median(&mut drain_ms) };
    r.check(
        &format!("our own passes (page copies + scatter + compare + readback copies) within {CARD_BUDGET_MS:.0} ms of card time a frame (median)"),
        mid <= CARD_BUDGET_MS,
        format!(
            "median {mid:.2} ms, worst {worst:.2} ms, {over} of {} frames over; sync_drain_ms median {mid_drain:.2} (to the end of each sync list's opening barrier: earlier card work draining, in no budget; with it {:.2})",
            load.frames,
            mid + mid_drain
        ),
    );
    Ok(())
}
