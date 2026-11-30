//! (a) The mirror over a session: one reserved buffer for the whole process, bound a little at a
//! time over minutes as title memory would appear (small bursts of 1-4 tile-mapping calls, regions
//! of 64 KiB-4 MiB), while shaders read already-bound parts of the same mirror and other card memory
//! (ballast) is allocated. Every tile carries a stamp naming its mirror tile and heap tile, checked
//! at the end through the mirror and directly through each heap (a placed buffer over the heap), so
//! a tile mapped to the wrong heap tile, or two tiles sharing one, show. The process then exits with
//! the mirror live (cleanly, or killing itself), as a game session ends.
//!
//! Selected only by name (`--only session`).

use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;

use super::{LIMIT, Options, Rng, compare, fill, pattern};
use crate::Report;
use crate::gpu::{Bind, Gpu, R, TILE, uav_barrier};
use crate::program::{Read, SUM_GROUP_BYTES, copy, sum};

const GIB: u64 = 1 << 30;
const HEAP_TILES: u32 = 1024;
const MAX_REGION_TILES: u32 = 64;
const MAGIC: u32 = 0x5E55_0000;

/// One tile's stamp: magic, mirror tile, heap index, heap tile.
fn stamp(mirror_tile: u32, heap: u32, heap_tile: u32) -> [u32; 4] {
    [MAGIC ^ mirror_tile.rotate_left(13), mirror_tile, heap, heap_tile]
}

/// How the process ends after the report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// Objects released, then a normal return.
    Clean,
    /// Process exit with the mirror and everything else live.
    Live,
    /// The process kills itself with everything live.
    Kill,
}

pub fn run(gpu: &Gpu, o: &Options) -> Report {
    let mut r = Report::new("session");
    if let Err(e) = body(gpu, o, &mut r) {
        r.check("ran", false, e);
    }
    r
}

struct Tile {
    at: u32,
    heap: u32,
    heap_tile: u32,
}

fn body(gpu: &Gpu, o: &Options, r: &mut Report) -> R<()> {
    let vsize = u64::from(o.mirror_gib) * GIB;
    let mirror_tiles = (vsize / TILE) as u32;
    let target = u64::from(o.session_gib) * GIB / TILE;
    let duration = Duration::from_secs(u64::from(o.session_minutes) * 60);
    let mut rng = Rng::new(0x5E55);
    let copier = gpu.program(&copy(Read::Raw))?;
    let summer = gpu.program(&sum())?;

    // Ballast: other card memory, allocated up front and touched.
    let mut ballast = Vec::new();
    for _ in 0..o.ballast_gib * 4 {
        let b = gpu.card_buffer(256 << 20)?;
        fill(gpu, &b, 0, &[1, 2, 3, 4])?;
        ballast.push(b);
    }
    r.say(format!("ballast: {} GiB of committed card buffers", o.ballast_gib));

    let mirror = gpu.reserved(vsize)?;
    let mut used = vec![false; mirror_tiles as usize];
    let mut heaps: Vec<ID3D12Heap> = Vec::new();
    let mut heap_next = HEAP_TILES;
    let mut tiles: Vec<Tile> = Vec::new();
    // Regions: (first tile, tile count).
    let mut regions: Vec<(u32, u32)> = Vec::new();

    // A hot range bound first: the busy reads stream over it while later binds arrive.
    let hot_tiles = 2048u32; // 128 MiB
    let hot_at = mirror_tiles / 2;
    let hot_heap = gpu.card_heap(u64::from(hot_tiles) * TILE)?;
    gpu.map_tiles(&mirror, &hot_heap, &[Bind { at: hot_at, heap_tile: 0, count: hot_tiles }]);
    used[hot_at as usize..(hot_at + hot_tiles) as usize].fill(true);
    let hot_base = u64::from(hot_at) * TILE;
    let chunk: Vec<u32> = (0..(1u32 << 20)).map(|i| pattern(0x77, i)).collect();
    for k in 0..(u64::from(hot_tiles) * TILE) / (4 << 20) {
        fill(gpu, &mirror, hot_base + k * (4 << 20), &chunk)?;
    }
    let busy_out = gpu.card_buffer(8 << 20)?;
    gpu.raw_srv(100, &mirror, hot_base, u64::from(hot_tiles) * TILE);
    gpu.raw_uav(101, &busy_out, 0, 8 << 20);

    let start = Instant::now();
    let (mut bursts, mut calls, mut steps, mut probes) = (0u32, 0u32, 0u32, 0u32);
    let (mut bound, mut probe_bad) = (0u64, 0usize);
    let mut first_bad = String::new();
    let mut last_report = Instant::now();
    while start.elapsed() < duration {
        steps += 1;
        // Busy reads of the mirror's hot range, not waited for.
        gpu.submit(|l| {
            for _ in 0..4 {
                gpu.dispatch(l, &summer, 100, ((u64::from(hot_tiles) * TILE) / SUM_GROUP_BYTES) as u32);
                // SAFETY: live resource.
                unsafe { l.ResourceBarrier(&[uav_barrier(&busy_out)]) };
            }
            Ok(())
        })?;
        // Binds paced over the session.
        let due = (target as f64 * start.elapsed().as_secs_f64() / duration.as_secs_f64()) as u64;
        if bound < due {
            let first_tile = tiles.len();
            for _ in 0..1 + rng.below(4) {
                let counts: Vec<u32> = (0..16).map(|_| 1 + rng.below(u64::from(MAX_REGION_TILES)) as u32).collect();
                if heap_next + counts.iter().sum::<u32>() > HEAP_TILES {
                    heaps.push(gpu.card_heap(u64::from(HEAP_TILES) * TILE)?);
                    heap_next = 0;
                }
                let h = heaps.len() as u32 - 1;
                let mut binds = Vec::new();
                for count in counts {
                    let at = loop {
                        let at = rng.below(u64::from(mirror_tiles - count)) as u32;
                        if !used[at as usize..(at + count) as usize].iter().any(|&u| u) {
                            break at;
                        }
                    };
                    used[at as usize..(at + count) as usize].fill(true);
                    binds.push(Bind { at, heap_tile: heap_next, count });
                    for k in 0..count {
                        tiles.push(Tile { at: at + k, heap: h, heap_tile: heap_next + k });
                    }
                    regions.push((at, count));
                    heap_next += count;
                    bound += u64::from(count);
                }
                gpu.map_tiles(&mirror, heaps.last().expect("heap"), &binds);
                calls += 1;
            }
            bursts += 1;
            // Stamp every new tile (16 bytes at its start), on the queue right after the binds.
            let new = &tiles[first_tile..];
            let data: Vec<u32> = new.iter().flat_map(|t| stamp(t.at, t.heap, t.heap_tile)).collect();
            let up = gpu.upload(&data)?;
            gpu.submit(|l| {
                for (k, t) in new.iter().enumerate() {
                    // SAFETY: in range.
                    unsafe { l.CopyBufferRegion(&mirror, u64::from(t.at) * TILE, &up, (k * 16) as u64, 16) };
                }
                Ok(())
            })?;
            gpu.wait(LIMIT)?;
        }
        // Now and then a shader reads a few bound regions' stamps through the mirror.
        if steps % 20 == 0 && !regions.is_empty() {
            for _ in 0..4 {
                let (at, count) = regions[rng.below(regions.len() as u64) as usize];
                let k = rng.below(u64::from(count)) as u32;
                let t = tiles.iter().rev().find(|t| t.at == at + k).expect("tile");
                gpu.raw_srv(0, &mirror, u64::from(t.at) * TILE, 64 * 4);
                let got = super::probe(gpu, &copier, 0, 64)?;
                let (n, what) = compare(&got[..4], &stamp(t.at, t.heap, t.heap_tile));
                probes += 1;
                if n > 0 && first_bad.is_empty() {
                    first_bad = format!("probe at {:.0} s: {what}", start.elapsed().as_secs_f64());
                }
                probe_bad += n;
            }
        }
        gpu.wait(LIMIT)?;
        if let Some(e) = gpu.removed() {
            return Err(format!("device removed at {:.0} s: {e}", start.elapsed().as_secs_f64()));
        }
        if last_report.elapsed() > Duration::from_secs(60) {
            last_report = Instant::now();
            println!(
                "  [session] {:.0} s: {:.2} GiB bound in {bursts} bursts ({calls} calls), {} heaps",
                start.elapsed().as_secs_f64(),
                bound as f64 * TILE as f64 / GIB as f64,
                heaps.len()
            );
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    r.say(format!(
        "session: {:.0} s, {} regions, {} tiles ({:.2} GiB) in {bursts} bursts ({calls} calls) over {} heaps, \
         {steps} steps of busy mirror reads, {probes} shader probes",
        start.elapsed().as_secs_f64(),
        regions.len(),
        tiles.len(),
        bound as f64 * TILE as f64 / GIB as f64,
        heaps.len()
    ));
    r.check("session: shader probes of stamps through the mirror", probe_bad == 0, if first_bad.is_empty() { format!("{probes} probes right") } else { first_bad.clone() });

    // Every tile's stamp through the mirror, and through its heap directly.
    let want: Vec<u32> = tiles.iter().flat_map(|t| stamp(t.at, t.heap, t.heap_tile)).collect();
    let rb = gpu.readback((tiles.len() * 16) as u64)?;
    gpu.run(LIMIT, |l| {
        for (k, t) in tiles.iter().enumerate() {
            // SAFETY: in range.
            unsafe { l.CopyBufferRegion(&rb, (k * 16) as u64, &mirror, u64::from(t.at) * TILE, 16) };
        }
        Ok(())
    })?;
    let (n, what) = compare(&gpu.read(&rb, 0, tiles.len() * 4)?, &want);
    r.check("session: every tile's stamp through the mirror", n == 0, what);
    let placed: Vec<ID3D12Resource> = heaps
        .iter()
        .map(|h| gpu.placed(h, 0, u64::from(HEAP_TILES) * TILE))
        .collect::<R<_>>()?;
    let rb2 = gpu.readback((tiles.len() * 16) as u64)?;
    gpu.run(LIMIT, |l| {
        for (k, t) in tiles.iter().enumerate() {
            // SAFETY: in range.
            unsafe {
                l.CopyBufferRegion(&rb2, (k * 16) as u64, &placed[t.heap as usize], u64::from(t.heap_tile) * TILE, 16)
            };
        }
        Ok(())
    })?;
    let (n, what) = compare(&gpu.read(&rb2, 0, tiles.len() * 4)?, &want);
    r.check("session: every tile's stamp read directly from its heap tile", n == 0, what);
    let (n, what) = compare(&super::copy_out(gpu, &mirror, hot_base, 1 << 20)?, &chunk);
    r.check("session: the hot range still holds its data", n == 0, what);

    if o.exit != Exit::Clean {
        println!("RESULT session {} (exit {:?} with the mirror live)", if r.pass { "PASS" } else { "FAIL" }, o.exit);
        // Leave the objects alive: the process ends with the mirror bound, as a game session does.
        std::mem::forget(placed);
        std::mem::forget(heaps);
        std::mem::forget(mirror);
        std::mem::forget(ballast);
        std::mem::forget(hot_heap);
        use std::io::Write;
        let _ = std::io::stdout().flush();
        if o.exit == Exit::Kill {
            // SAFETY: ends this process.
            unsafe {
                let _ = windows::Win32::System::Threading::TerminateProcess(
                    windows::Win32::System::Threading::GetCurrentProcess(),
                    9,
                );
            }
        }
        std::process::exit(if r.pass { 0 } else { 1 });
    }
    Ok(())
}
