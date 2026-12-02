//! (a) Mirror shape: one reserved (tiled) buffer whose 64 KiB tiles are bound once from card heaps,
//! against committed regions (one committed buffer per title region).
//!
//! Parts:
//! - capacity: the largest reserved buffer the stack makes;
//! - mapping: aliases (two tiles on one heap tile) and reads of tiles never bound;
//! - read cost: a translated shader reading 128 MiB through a raw view on a committed buffer, on a
//!   reserved buffer bound contiguously, and on one whose tiles come from shuffled heap places;
//! - soak: bursts of binds like a world load (many `UpdateTileMappings` calls, each with many
//!   regions, queued behind running card work), every tile bound once and never rebound, each region
//!   stamped and read back after its burst and again at the end of the round; a fresh mirror per round.
//!   The same bursts as committed-region creations for comparison.
//!
//! The kernel log (NVRM / Xid) is the wrapper's: zero driver lines under the soak is the bar.

use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;

use super::{LIMIT, Options, Rng, compare, copy_out, fill, median, pattern, probe};
use crate::Report;
use crate::gpu::{Bind, Gpu, Program, R, TILE, transition, uav_barrier};
use crate::program::{GROUP, Read, SUM_GROUP_BYTES, copy, gather, sum};

const GIB: u64 = 1 << 30;
/// Tiles per card heap of the soak (64 MiB heaps).
const HEAP_TILES: u32 = 1024;
/// Regions per tile-mapping call, and the most tiles a region takes.
const REGIONS_PER_CALL: usize = 16;
/// (Up to 4 MiB: above vkd3d-proton's 2 MiB suballocation block, so committed regions reach the
/// driver as allocations of their own.)
const MAX_REGION_TILES: u32 = 64;
/// Dwords stamped at the start of each region.
const STAMP: usize = 256;

pub fn run(gpu: &Gpu, o: &Options) -> Report {
    let mut r = Report::new("mirror");
    if let Err(e) = body(gpu, o, &mut r) {
        r.check("ran", false, e);
    }
    r
}

fn body(gpu: &Gpu, o: &Options, r: &mut Report) -> R<()> {
    let vsize = capacity(gpu, o, r)?;
    let copier = gpu.program(&copy(Read::Raw))?;
    mapping(gpu, &copier, vsize, r)?;
    read_cost(gpu, o, vsize, r)?;
    gather_cost(gpu, o, vsize, r)?;
    let busy = Busy::new(gpu)?;
    for round in 0..o.soak_rounds {
        soak(gpu, o, &copier, &busy, vsize, round, Shape::Reserved, r)?;
    }
    if o.regions {
        for round in 0..o.soak_rounds {
            soak(gpu, o, &copier, &busy, vsize, round, Shape::Committed, r)?;
        }
    }
    Ok(())
}

/// The largest reserved buffer among a few sizes, and the size the soak uses.
fn capacity(gpu: &Gpu, o: &Options, r: &mut Report) -> R<u64> {
    let mut ok = Vec::new();
    for gib in o.capacity_gib.iter().map(|&g| u64::from(g)) {
        let t = Instant::now();
        let made = gpu.reserved(gib * GIB);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        match made {
            Ok(_) => {
                r.say(format!("capacity: reserved buffer of {gib} GiB made in {ms:.2} ms"));
                ok.push(gib);
            }
            Err(e) => r.say(format!("capacity: reserved buffer of {gib} GiB refused: {e}")),
        }
    }
    let want = u64::from(o.mirror_gib);
    let size = if ok.contains(&want) || gpu.reserved(want * GIB).is_ok() {
        want
    } else {
        ok.iter().copied().filter(|&g| g <= want).max().unwrap_or(0)
    };
    r.check(&format!("reserved buffer of {} GiB for the soak", o.mirror_gib), size == want, format!("{size} GiB"));
    if size == 0 {
        return Err("no reserved buffer".into());
    }
    Ok(size * GIB)
}

/// Aliases and unbound tiles.
fn mapping(gpu: &Gpu, copier: &Program, vsize: u64, r: &mut Report) -> R<()> {
    let heap = gpu.card_heap(4 * TILE)?;
    let m = gpu.reserved(vsize)?;
    let (x, y) = ((vsize / TILE / 3) as u32, (vsize / TILE * 2 / 3) as u32);
    gpu.map_tiles(&m, &heap, &[Bind { at: x, heap_tile: 1, count: 1 }, Bind { at: y, heap_tile: 1, count: 1 }]);
    let data: Vec<u32> = (0..4096).map(|i| pattern(0xA1, i)).collect();
    fill(gpu, &m, u64::from(x) * TILE + 512, &data)?;
    let got = copy_out(gpu, &m, u64::from(y) * TILE + 512, data.len())?;
    let (bad, what) = compare(&got, &data);
    r.check("alias: written through one tile, copied out through its alias", bad == 0, what);
    gpu.raw_srv(0, &m, u64::from(y) * TILE + 512, 4096 * 4);
    let got = probe(gpu, copier, 0, 4096)?;
    let (bad, what) = compare(&got, &data);
    r.check("alias: read by a shader through the alias", bad == 0, what);
    // A view over tiles never bound: reads give zeros (tiled tier 2 and up), and the device stays.
    gpu.raw_srv(0, &m, u64::from(x + 7) * TILE, 4096 * 4);
    let got = probe(gpu, copier, 0, 4096)?;
    let zeros = got.iter().filter(|&&w| w == 0).count();
    r.check("unbound tiles: a shader read does not lose the device", gpu.removed().is_none(), "device present");
    r.say(format!("record: unbound tiles read {zeros} of 4096 dwords as zero"));
    Ok(())
}

/// Shader read cost of 128 MiB on the three buffer shapes.
fn read_cost(gpu: &Gpu, o: &Options, vsize: u64, r: &mut Report) -> R<()> {
    let bytes = 128u64 << 20;
    let tiles = (bytes / TILE) as u32;
    let groups = (bytes / SUM_GROUP_BYTES) as u32;
    let prog = gpu.program(&sum())?;
    let out_bytes = u64::from(groups) * 64 * 4;
    let out = gpu.card_buffer(out_bytes)?;
    let chunk: Vec<u32> = (0..(1u32 << 20)).map(|i| pattern(0x5A, i)).collect();
    let up = gpu.upload(&chunk)?;

    let committed = gpu.card_buffer(bytes)?;
    let heap_a = gpu.card_heap(bytes)?;
    let contiguous = gpu.reserved(bytes)?;
    gpu.map_tiles(&contiguous, &heap_a, &[Bind { at: 0, heap_tile: 0, count: tiles }]);
    let heap_b = gpu.card_heap(bytes)?;
    let scattered = gpu.reserved(vsize)?;
    let start = (vsize / TILE * 5 / 8) as u32;
    let mut perm: Vec<u32> = (0..tiles).collect();
    let mut rng = Rng::new(0x5eed);
    for i in (1..perm.len()).rev() {
        perm.swap(i, rng.below(i as u64 + 1) as usize);
    }
    for call in perm.chunks(128).enumerate() {
        let binds: Vec<Bind> = call
            .1
            .iter()
            .enumerate()
            .map(|(k, &h)| Bind { at: start + (call.0 * 128 + k) as u32, heap_tile: h, count: 1 })
            .collect();
        gpu.map_tiles(&scattered, &heap_b, &binds);
    }
    let shapes: [(&str, &ID3D12Resource, u64); 3] = [
        ("committed", &committed, 0),
        ("reserved, contiguous tiles", &contiguous, 0),
        ("reserved, shuffled tiles at a high offset", &scattered, u64::from(start) * TILE),
    ];
    let mut results = Vec::new();
    let mut sums = Vec::new();
    for (name, buf, base) in shapes {
        gpu.run(LIMIT, |l| {
            for k in 0..bytes / (4 << 20) {
                // SAFETY: in range.
                unsafe { l.CopyBufferRegion(buf, base + k * (4 << 20), &up, 0, 4 << 20) };
            }
            Ok(())
        })?;
        gpu.raw_srv(0, buf, base, bytes);
        gpu.raw_uav(1, &out, 0, out_bytes);
        let reps = o.reps.max(4);
        let rb = gpu.readback(u64::from(reps + 4) * 8)?;
        gpu.run(LIMIT, |l| {
            gpu.timestamp(l, 0);
            for k in 0..reps + 3 {
                gpu.dispatch(l, &prog, 0, groups);
                // SAFETY: live resource.
                unsafe { l.ResourceBarrier(&[uav_barrier(&out)]) };
                gpu.timestamp(l, k + 1);
            }
            gpu.resolve_timestamps(l, reps + 4, &rb);
            Ok(())
        })?;
        let ts = gpu.read(&rb, 0, (reps as usize + 4) * 2)?;
        let ts: Vec<u64> = ts.chunks(2).map(|c| u64::from(c[0]) | u64::from(c[1]) << 32).collect();
        // The first three are warm-up.
        let mut ms: Vec<f64> = (3..reps as usize + 3).map(|k| gpu.ms(ts[k + 1] - ts[k])).collect();
        let med = median(&mut ms);
        let (lo, hi) = (ms[0], ms[ms.len() - 1]);
        r.say(format!(
            "read cost: {name}: median {med:.3} ms ({:.0} GB/s), range {lo:.3}-{hi:.3} over {reps}",
            bytes as f64 / med / 1e6
        ));
        results.push(med);
        sums.push(copy_out_uav(gpu, &out, 4096)?);
    }
    r.check("read cost: the three shapes compute the same sums", sums.iter().all(|s| *s == sums[0]), "first 4096 sums");
    r.say(format!(
        "read cost: reserved/committed {:.3} (contiguous), {:.3} (shuffled)",
        results[1] / results[0],
        results[2] / results[0]
    ));
    Ok(())
}

/// Random reads: one dependent dword load per thread at a random place of the working set (address
/// translation and latency, not bandwidth), over 2 GiB and over 256 MiB, on: a committed buffer; a
/// reserved one with tiles from 32 heaps of 64 MiB in shuffled order; the same in order (each heap's
/// tiles contiguous, 2 MiB aligned); a reserved one bound in order from one 2 GiB heap; and a buffer
/// placed over that heap. Separates page-size effects from tile order.
fn gather_cost(gpu: &Gpu, o: &Options, vsize: u64, r: &mut Report) -> R<()> {
    let ws = 2u64 << 30;
    let tiles = (ws / TILE) as u32;
    let groups = 32_768u32;
    let n = groups * GROUP;
    let prog = gpu.program(&gather())?;
    let mut rng = Rng::new(0x6a7);
    let index_for = |rng: &mut Rng, span_tiles: u32| -> Vec<u32> {
        (0..n).map(|_| (rng.below(u64::from(span_tiles)) * TILE + rng.below(TILE / 4) * 4) as u32).collect()
    };
    let sets = [
        ("2 GiB", index_for(&mut rng, tiles)),
        ("1 GiB", index_for(&mut rng, tiles / 2)),
        ("512 MiB", index_for(&mut rng, tiles / 4)),
        ("256 MiB", index_for(&mut rng, tiles / 8)),
    ];
    let idx: Vec<ID3D12Resource> = sets
        .iter()
        .map(|(_, ix)| {
            let b = gpu.card_buffer(u64::from(n) * 4)?;
            fill(gpu, &b, 0, ix)?;
            Ok(b)
        })
        .collect::<R<_>>()?;
    let out = gpu.card_buffer(u64::from(n) * 4)?;
    let chunk: Vec<u32> = (0..(1u32 << 20)).map(|i| pattern(0x6B, i)).collect();
    let up = gpu.upload(&chunk)?;

    let committed = gpu.card_buffer(ws)?;
    let heaps: Vec<ID3D12Heap> = (0..32).map(|_| gpu.card_heap(64 << 20)).collect::<R<_>>()?;
    let start = (vsize / TILE * 3 / 8) as u32; // 2 MiB aligned
    let shuffled = gpu.reserved(vsize)?;
    let mut perm: Vec<u32> = (0..tiles).collect();
    for i in (1..perm.len()).rev() {
        perm.swap(i, rng.below(i as u64 + 1) as usize);
    }
    for (h, heap) in heaps.iter().enumerate() {
        let binds: Vec<Bind> = (0..tiles)
            .filter(|&i| perm[i as usize] / HEAP_TILES == h as u32)
            .map(|i| Bind { at: start + i, heap_tile: perm[i as usize] % HEAP_TILES, count: 1 })
            .collect();
        for call in binds.chunks(256) {
            gpu.map_tiles(&shuffled, heap, call);
        }
    }
    let ordered = gpu.reserved(vsize)?;
    for (h, heap) in heaps.iter().enumerate() {
        gpu.map_tiles(&ordered, heap, &[Bind { at: start + h as u32 * HEAP_TILES, heap_tile: 0, count: HEAP_TILES }]);
    }
    // In order but one tile off the 2 MiB grid (mirror offset ≢ heap offset mod 2 MiB).
    let shifted = gpu.reserved(vsize)?;
    for (h, heap) in heaps.iter().enumerate() {
        gpu.map_tiles(&shifted, heap, &[Bind { at: start + 1 + h as u32 * HEAP_TILES, heap_tile: 0, count: HEAP_TILES }]);
    }
    // Packed regions as a core would bind title regions: random 1-64 tiles each, one after another in
    // the mirror, heap space taken from a cursor. `aligned`: the cursor first moves so that the heap
    // offset ≡ mirror offset (mod 2 MiB, 32 tiles); otherwise regions sit wherever the cursor is.
    // (Their own heaps: aligned packing leaves gaps.)
    let pheaps: Vec<ID3D12Heap> = (0..48).map(|_| gpu.card_heap(64 << 20)).collect::<R<_>>()?;
    let packed = |aligned: bool, rng: &mut Rng| -> R<ID3D12Resource> {
        let heaps = &pheaps;
        let m = gpu.reserved(vsize)?;
        let (mut at, mut h, mut cur) = (0u32, 0usize, 0u32);
        let mut calls: Vec<(usize, Bind)> = Vec::new();
        while at < tiles {
            let count = (1 + rng.below(64) as u32).min(tiles - at);
            if aligned {
                cur += ((start + at) % 32 + 32 - cur % 32) % 32;
            }
            if cur + count > HEAP_TILES {
                h += 1;
                cur = if aligned { (start + at) % 32 } else { 0 };
            }
            if h >= heaps.len() {
                break;
            }
            calls.push((h, Bind { at: start + at, heap_tile: cur, count }));
            cur += count;
            at += count;
        }
        if at < tiles {
            return Err(format!("packed ({aligned}): heaps ran out at tile {at}"));
        }
        for (k, heap) in heaps.iter().enumerate() {
            let b: Vec<Bind> = calls.iter().filter(|c| c.0 == k).map(|c| c.1).collect();
            for call in b.chunks(64) {
                gpu.map_tiles(&m, heap, call);
            }
        }
        Ok(m)
    };
    let packed_any = packed(false, &mut rng)?;
    let packed_aligned = packed(true, &mut rng);
    let big_heap = gpu.card_heap(ws)?;
    let one_heap = gpu.reserved(vsize)?;
    gpu.map_tiles(&one_heap, &big_heap, &[Bind { at: start, heap_tile: 0, count: tiles }]);
    let placed = gpu.placed(&big_heap, 0, ws)?;
    let base = u64::from(start) * TILE;
    let mut shapes: Vec<(&str, &ID3D12Resource, u64)> = vec![
        ("committed", &committed, 0),
        ("reserved, 64 MiB heaps, shuffled tiles", &shuffled, base),
        ("reserved, 64 MiB heaps, tiles in order", &ordered, base),
        ("reserved, in order, one tile off the 2 MiB grid", &shifted, base + TILE),
        ("reserved, packed 1-64-tile regions, unaligned", &packed_any, base),
        ("reserved, one 2 GiB heap, in order", &one_heap, base),
        ("placed over the 2 GiB heap", &placed, 0),
    ];
    match &packed_aligned {
        Ok(m) => shapes.insert(5, ("reserved, packed regions, heap ≡ mirror mod 2 MiB", m, base)),
        Err(e) => r.say(format!("record: {e}")),
    }
    for (k, (set, index)) in sets.iter().enumerate() {
        let mut meds = Vec::new();
        for &(name, buf, b0) in &shapes {
            gpu.run(LIMIT, |l| {
                for c in 0..ws / (4 << 20) {
                    // SAFETY: in range.
                    unsafe { l.CopyBufferRegion(buf, b0 + c * (4 << 20), &up, 0, 4 << 20) };
                }
                Ok(())
            })?;
            gpu.raw_srv(200, buf, b0, ws);
            gpu.raw_uav(201, &out, 0, u64::from(n) * 4);
            gpu.raw_srv(202, &idx[k], 0, u64::from(n) * 4);
            let reps = o.reps.max(4);
            let rb = gpu.readback(u64::from(reps + 4) * 8)?;
            gpu.run(LIMIT, |l| {
                gpu.timestamp(l, 0);
                for q in 0..reps + 3 {
                    gpu.dispatch(l, &prog, 200, groups);
                    // SAFETY: live resource.
                    unsafe { l.ResourceBarrier(&[uav_barrier(&out)]) };
                    gpu.timestamp(l, q + 1);
                }
                gpu.resolve_timestamps(l, reps + 4, &rb);
                Ok(())
            })?;
            let ts = gpu.read(&rb, 0, (reps as usize + 4) * 2)?;
            let ts: Vec<u64> = ts.chunks(2).map(|c| u64::from(c[0]) | u64::from(c[1]) << 32).collect();
            let mut ms: Vec<f64> = (3..reps as usize + 3).map(|q| gpu.ms(ts[q + 1] - ts[q])).collect();
            let med = median(&mut ms);
            meds.push(med);
            let got = copy_out_uav(gpu, &out, n as usize)?;
            let want: Vec<u32> = index.iter().map(|&b| chunk[((b as usize) % (4 << 20)) / 4]).collect();
            let (bad, what) = compare(&got, &want);
            r.check(&format!("random reads {set}: {name}: right dwords"), bad == 0, what);
            r.say(format!(
                "random reads {set}: {name}: median {med:.3} ms for {n} dependent loads, range {:.3}-{:.3}, x{:.2} of committed",
                ms[0],
                ms[ms.len() - 1],
                med / meds[0]
            ));
        }
    }
    Ok(())
}

fn copy_out_uav(gpu: &Gpu, out: &ID3D12Resource, n: usize) -> R<Vec<u32>> {
    let rb = gpu.readback((n * 4) as u64)?;
    gpu.run(LIMIT, |l| {
        // SAFETY: live resources.
        unsafe {
            l.ResourceBarrier(&[transition(out, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            l.CopyBufferRegion(&rb, 0, out, 0, (n * 4) as u64);
        }
        Ok(())
    })?;
    gpu.read(&rb, 0, n)
}

/// Card work to queue binds behind: `sum` over 128 MiB a few times (a few ms).
pub(super) struct Busy {
    prog: Program,
    src: ID3D12Resource,
    out: ID3D12Resource,
}

impl Busy {
    pub(super) fn new(gpu: &Gpu) -> R<Busy> {
        Ok(Busy {
            prog: gpu.program(&sum())?,
            src: gpu.card_buffer(128 << 20)?,
            out: gpu.card_buffer(8 << 20)?,
        })
    }

    /// Submits the busy list without waiting (views at slots 100, 101).
    pub(super) fn submit(&self, gpu: &Gpu) -> R<()> {
        gpu.raw_srv(100, &self.src, 0, 128 << 20);
        gpu.raw_uav(101, &self.out, 0, 8 << 20);
        gpu.submit(|l| {
            for _ in 0..6 {
                gpu.dispatch(l, &self.prog, 100, ((128 << 20) / SUM_GROUP_BYTES) as u32);
                // SAFETY: live resource.
                unsafe { l.ResourceBarrier(&[uav_barrier(&self.out)]) };
            }
            Ok(())
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shape {
    Reserved,
    Committed,
}

/// One region of the soak: where it is and its stamp.
struct Region {
    /// Reserved: first tile in the mirror. Committed: index into `buffers`.
    at: u32,
    tiles: u32,
    stamp_tag: u32,
}

#[allow(clippy::too_many_arguments)]
fn soak(
    gpu: &Gpu,
    o: &Options,
    copier: &Program,
    busy: &Busy,
    vsize: u64,
    round: u32,
    shape: Shape,
    r: &mut Report,
) -> R<()> {
    let label = match shape {
        Shape::Reserved => "soak reserved",
        Shape::Committed => "soak committed regions",
    };
    let target = u64::from(o.soak_gib) * GIB / TILE;
    let mirror_tiles = (vsize / TILE) as u32;
    let mut rng = Rng::new(0xC0FFEE ^ u64::from(round) << 8 ^ shape as u64);
    let mirror = match shape {
        Shape::Reserved => Some(gpu.reserved(vsize)?),
        Shape::Committed => None,
    };
    let mut used = vec![false; mirror_tiles as usize];
    let mut heaps: Vec<ID3D12Heap> = Vec::new();
    let mut heap_next = HEAP_TILES; // forces the first heap
    let mut buffers: Vec<ID3D12Resource> = Vec::new();
    let mut regions: Vec<Region> = Vec::new();
    let (mut bound, mut bursts, mut calls) = (0u64, 0u32, 0u32);
    let (mut bind_ms_max, mut bind_ms_sum, mut wait_ms_max, mut heap_ms) = (0f64, 0f64, 0f64, 0f64);
    let mut stamp_bad = 0usize;
    let mut first_bad = String::new();
    let start = Instant::now();
    while bound < target {
        busy.submit(gpu)?;
        let first_region = regions.len();
        let t = Instant::now();
        for _ in 0..o.burst_calls {
            match shape {
                Shape::Reserved => {
                    let counts: Vec<u32> =
                        (0..REGIONS_PER_CALL).map(|_| 1 + rng.below(u64::from(MAX_REGION_TILES)) as u32).collect();
                    if heap_next + counts.iter().sum::<u32>() > HEAP_TILES {
                        let th = Instant::now();
                        heaps.push(gpu.card_heap(u64::from(HEAP_TILES) * TILE)?);
                        heap_ms += th.elapsed().as_secs_f64() * 1e3;
                        heap_next = 0;
                    }
                    let mut binds = Vec::with_capacity(REGIONS_PER_CALL);
                    for tiles in counts {
                        let at = loop {
                            let at = rng.below(u64::from(mirror_tiles - tiles)) as u32;
                            if !used[at as usize..(at + tiles) as usize].iter().any(|&u| u) {
                                break at;
                            }
                        };
                        used[at as usize..(at + tiles) as usize].fill(true);
                        binds.push(Bind { at, heap_tile: heap_next, count: tiles });
                        heap_next += tiles;
                        regions.push(Region { at, tiles, stamp_tag: rng.next() as u32 });
                        bound += u64::from(tiles);
                    }
                    gpu.map_tiles(mirror.as_ref().expect("reserved"), heaps.last().expect("heap"), &binds);
                }
                Shape::Committed => {
                    for _ in 0..REGIONS_PER_CALL {
                        let tiles = 1 + rng.below(u64::from(MAX_REGION_TILES)) as u32;
                        buffers.push(gpu.card_buffer(u64::from(tiles) * TILE)?);
                        regions.push(Region { at: buffers.len() as u32 - 1, tiles, stamp_tag: rng.next() as u32 });
                        bound += u64::from(tiles);
                    }
                }
            }
            calls += 1;
        }
        let ms = t.elapsed().as_secs_f64() * 1e3;
        bind_ms_max = bind_ms_max.max(ms);
        bind_ms_sum += ms;
        bursts += 1;
        // Stamp the new regions (first STAMP dwords) right after the binds, on the same queue.
        let new = &regions[first_region..];
        let stamps: Vec<u32> = new
            .iter()
            .flat_map(|g| (0..STAMP as u32).map(move |i| pattern(0, i) ^ g.stamp_tag))
            .collect();
        let up = gpu.upload(&stamps)?;
        // Stamped at a committed region's last tile, so a short buffer would show.
        let place = |g: &Region| place_of(shape, mirror.as_ref(), &buffers, g);
        let tw = Instant::now();
        gpu.run(LIMIT, |l| {
            for (k, g) in new.iter().enumerate() {
                let (res, off) = place(g);
                // SAFETY: in range.
                unsafe { l.CopyBufferRegion(&res, off, &up, (k * STAMP * 4) as u64, (STAMP * 4) as u64) };
            }
            Ok(())
        })?;
        wait_ms_max = wait_ms_max.max(tw.elapsed().as_secs_f64() * 1e3);
        // Read back by copies, and a few by a shader.
        let (n, what) = verify(gpu, new, &stamps, place)?;
        if n > 0 && first_bad.is_empty() {
            first_bad = format!("burst {bursts}: {what}");
        }
        stamp_bad += n;
        for k in 0..4usize {
            let i = (rng.below(new.len() as u64)) as usize;
            let (res, off) = place(&new[i]);
            gpu.raw_srv(0, &res, off, (STAMP * 4) as u64);
            let got = probe(gpu, copier, 0, STAMP as u32)?;
            let (n, what) = compare(&got, &stamps[i * STAMP..][..STAMP]);
            if n > 0 && first_bad.is_empty() {
                first_bad = format!("burst {bursts} shader probe {k}: {what}");
            }
            stamp_bad += n;
        }
        if let Some(e) = gpu.removed() {
            return Err(format!("{label} round {round}: device removed in burst {bursts}: {e}"));
        }
    }
    // Every region again at the end of the round: a later bind must not have moved an earlier one.
    let all: Vec<u32> = regions
        .iter()
        .flat_map(|g| (0..STAMP as u32).map(move |i| pattern(0, i) ^ g.stamp_tag))
        .collect();
    let place = |g: &Region| place_of(shape, mirror.as_ref(), &buffers, g);
    let (end_bad, what) = verify(gpu, &regions, &all, place)?;
    if end_bad > 0 && first_bad.is_empty() {
        first_bad = format!("end of round: {what}");
    }
    let secs = start.elapsed().as_secs_f64();
    r.say(format!(
        "{label} round {round}: {} regions, {} tiles ({:.2} GiB), {bursts} bursts of {} calls ({calls} calls), \
         {} heaps ({heap_ms:.0} ms making them); per burst: binds/creations {:.1} ms mean {bind_ms_max:.1} max, \
         first list after the burst waited {wait_ms_max:.1} ms max; {secs:.1} s",
        regions.len(),
        bound,
        bound as f64 * TILE as f64 / GIB as f64,
        o.burst_calls,
        heaps.len(),
        bind_ms_sum / f64::from(bursts.max(1)),
    ));
    r.check(
        &format!("{label} round {round}: stamps after each burst and at the end"),
        stamp_bad == 0 && end_bad == 0,
        if first_bad.is_empty() { format!("{} regions right", regions.len()) } else { first_bad },
    );
    // Release in the order a core would at exit.
    drop(mirror);
    drop(heaps);
    drop(buffers);
    gpu.wait(LIMIT)?;
    Ok(())
}

/// Where a region's stamp is.
fn place_of(shape: Shape, mirror: Option<&ID3D12Resource>, buffers: &[ID3D12Resource], g: &Region) -> (ID3D12Resource, u64) {
    match shape {
        Shape::Reserved => (mirror.expect("reserved").clone(), u64::from(g.at) * TILE),
        Shape::Committed => (buffers[g.at as usize].clone(), u64::from(g.tiles - 1) * TILE),
    }
}

/// Copies every region's stamp to a readback buffer and compares.
fn verify(
    gpu: &Gpu,
    regions: &[Region],
    stamps: &[u32],
    place: impl Fn(&Region) -> (ID3D12Resource, u64),
) -> R<(usize, String)> {
    let bytes = (regions.len() * STAMP * 4) as u64;
    let rb = gpu.readback(bytes)?;
    gpu.run(LIMIT, |l| {
        for (k, g) in regions.iter().enumerate() {
            let (res, off) = place(g);
            // SAFETY: in range.
            unsafe { l.CopyBufferRegion(&rb, (k * STAMP * 4) as u64, &res, off, (STAMP * 4) as u64) };
        }
        Ok(())
    })?;
    let got = gpu.read(&rb, 0, regions.len() * STAMP)?;
    Ok(compare(&got, stamps))
}
