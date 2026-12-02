//! M2a (Wave C): PC-memory tiles under the mirror. Can one reserved buffer have some of its 64 KiB
//! tiles backed by a heap in PC memory and others by card heaps, on this stack?
//!
//! Heap kinds tried for the PC side: custom (pool L0, write-combine), custom (pool L0, write-back),
//! readback, upload. Card heaps (default) beside them, as the mirror has today.
//!
//! Parts:
//! - where: a 256 MiB heap of each kind, made and written by the CPU, against the system's count of
//!   the process's card memory (local segment) and PC memory (non-local);
//! - basics, per kind: a mirror whose tiles alternate runs of 8 card tiles and 8 PC tiles. The CPU
//!   writes the PC tiles through a buffer placed over the PC heap (mapped once, kept mapped); the
//!   card reads them through the mirror by a copy and by a shader view across the seams; an alias;
//!   CPU writes seen at the next submission (rounds with card work queued ahead, and lists recorded
//!   before the write); card writes into PC tiles seen by the CPU; rebinding (PC -> card -> PC, to a
//!   second PC heap, to null and back);
//! - cost: the card's streaming and random reads from PC tiles against card tiles, a half-and-half
//!   mix, and the fallback (a second buffer: a buffer placed over the same PC heap); the CPU's write
//!   speed into the kind;
//! - soak, like session 2.1's: bursts of 16-region tile-mapping calls behind card work, a fresh
//!   64 GiB mirror each round, calls alternating PC heaps (stamped by the CPU) and card heaps
//!   (stamped by copies); then a quarter of the regions rebound to the other kind and stamped again;
//!   every stamp checked after its burst and at the end of the round. Rounds take the PC kinds in
//!   turn.
//!
//! Runs only when named (`--only pcmem`). The kernel log (NVRM / Xid) is the wrapper's: the bar is
//! zero driver lines. Synthetic data only.

use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;

use super::mirror::Busy;
use super::{LIMIT, Options, Rng, compare, copy_out, fill, median, pattern};
use crate::Report;
use crate::gpu::{Bind, Gpu, Program, R, TILE, buffer_desc, err, transition, uav_barrier};
use crate::program::{GROUP, Read, SUM_GROUP_BYTES, copy, gather, sum};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
/// Dwords in a tile.
const TW: usize = (TILE / 4) as usize;
/// Tiles per heap of the soak (64 MiB).
const HEAP_TILES: u32 = 1024;
const REGIONS_PER_CALL: usize = 16;
const MAX_REGION_TILES: u32 = 64;
/// Dwords stamped at the start of each soak region.
const STAMP: usize = 256;

#[derive(Clone, Copy)]
struct Kind {
    name: &'static str,
    props: D3D12_HEAP_PROPERTIES,
    /// The state of a buffer placed over the heap (upload and readback heaps fix it).
    state: D3D12_RESOURCE_STATES,
}

fn kinds() -> [Kind; 4] {
    let custom = |page| D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: page,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    };
    let typed = |t| D3D12_HEAP_PROPERTIES { Type: t, ..Default::default() };
    [
        Kind {
            name: "custom L0 write-combine",
            props: custom(D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE),
            state: D3D12_RESOURCE_STATE_COMMON,
        },
        Kind {
            name: "custom L0 write-back",
            props: custom(D3D12_CPU_PAGE_PROPERTY_WRITE_BACK),
            state: D3D12_RESOURCE_STATE_COMMON,
        },
        Kind { name: "readback", props: typed(D3D12_HEAP_TYPE_READBACK), state: D3D12_RESOURCE_STATE_COPY_DEST },
        Kind { name: "upload", props: typed(D3D12_HEAP_TYPE_UPLOAD), state: D3D12_RESOURCE_STATE_GENERIC_READ },
    ]
}

/// A heap of one PC kind with a buffer placed over all of it, mapped once and kept mapped.
struct PcHeap {
    heap: ID3D12Heap,
    /// The placed buffer: the CPU's way in, and the fallback shape (a second buffer in PC memory).
    whole: ID3D12Resource,
    ptr: *mut u8,
    size: u64,
}

impl PcHeap {
    fn new(gpu: &Gpu, kind: &Kind, size: u64) -> R<PcHeap> {
        let mut h: Option<ID3D12Heap> = None;
        // SAFETY: valid descriptions; out pointers live.
        unsafe {
            gpu.dev.CreateHeap(
                &D3D12_HEAP_DESC {
                    SizeInBytes: size,
                    Properties: kind.props,
                    Alignment: TILE,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                },
                &mut h,
            )
        }
        .map_err(|e| format!("heap refused: {}", err(e)))?;
        let heap = h.ok_or("no heap")?;
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: as above; the buffer covers the heap.
        unsafe {
            gpu.dev.CreatePlacedResource(
                &heap,
                0,
                &buffer_desc(size, D3D12_RESOURCE_FLAG_NONE),
                kind.state,
                None,
                &mut res,
            )
        }
        .map_err(|e| format!("buffer placed over the heap refused: {}", err(e)))?;
        let whole = res.ok_or("no resource")?;
        let mut p = std::ptr::null_mut();
        // SAFETY: a buffer on a CPU-visible heap; kept mapped while it lives.
        unsafe { whole.Map(0, None, Some(&mut p)) }.map_err(|e| format!("map refused: {}", err(e)))?;
        Ok(PcHeap { heap, whole, ptr: p.cast(), size })
    }

    /// CPU stores of `data` at byte `at`.
    fn write(&self, at: u64, data: &[u32]) {
        assert!(at % 4 == 0 && at + data.len() as u64 * 4 <= self.size);
        // SAFETY: inside the mapping (checked).
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(at as usize).cast::<u32>(), data.len()) };
    }

    /// CPU loads of `n` dwords at byte `at`.
    fn read(&self, at: u64, n: usize) -> Vec<u32> {
        assert!(at % 4 == 0 && at + n as u64 * 4 <= self.size);
        let mut v = vec![0u32; n];
        // SAFETY: inside the mapping (checked).
        unsafe { std::ptr::copy_nonoverlapping(self.ptr.add(at as usize).cast::<u32>(), v.as_mut_ptr(), n) };
        v
    }
}

/// The process's card memory (local) and PC memory (non-local) in use, as the system counts them.
fn usage(gpu: &Gpu) -> Option<(u64, u64)> {
    // SAFETY: plain queries into our structures.
    unsafe {
        let f: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
        let a: IDXGIAdapter3 = f.EnumAdapterByLuid(gpu.dev.GetAdapterLuid()).ok()?;
        let mut l = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut n = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut l).ok()?;
        a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut n).ok()?;
        Some((l.CurrentUsage, n.CurrentUsage))
    }
}

/// Maps `count` tiles of `res` from tile `at` to nothing.
fn unmap(gpu: &Gpu, res: &ID3D12Resource, any_heap: &ID3D12Heap, at: u32, count: u32) {
    let coord = D3D12_TILED_RESOURCE_COORDINATE { X: at, Y: 0, Z: 0, Subresource: 0 };
    let size = D3D12_TILE_REGION_SIZE { NumTiles: count, ..Default::default() };
    let flag = D3D12_TILE_RANGE_FLAG_NULL;
    let zero = 0u32;
    // SAFETY: one region and one range, arrays live through the call; the heap is ignored for null
    // ranges.
    unsafe {
        gpu.queue.UpdateTileMappings(
            res,
            1,
            Some(&raw const coord),
            Some(&raw const size),
            any_heap,
            1,
            Some(&raw const flag),
            Some(&raw const zero),
            Some(&raw const count),
            D3D12_TILE_MAPPING_FLAG_NONE,
        );
    }
}

/// A check that counts against the kind, not the proof: the proof's verdict is whether some PC kind
/// passes them all.
fn chk(r: &mut Report, ok_all: &mut bool, what: &str, ok: bool, detail: impl std::fmt::Display) {
    r.say(format!("{} {what}: {detail}", if ok { "ok  " } else { "FAIL" }));
    *ok_all &= ok;
}

pub fn run(gpu: &Gpu, o: &Options) -> Report {
    let mut r = Report::new("pcmem");
    if let Err(e) = body(gpu, o, &mut r) {
        r.check("ran", false, e);
    }
    r
}

fn body(gpu: &Gpu, o: &Options, r: &mut Report) -> R<()> {
    let copier = gpu.program(&copy(Read::Raw))?;
    let busy = Busy::new(gpu)?;
    let in_pc = place(gpu, r)?;
    let mut good: Vec<Kind> = Vec::new();
    for (k, kind) in kinds().iter().enumerate() {
        let mut ok = true;
        if let Err(e) = basics(gpu, kind, &copier, &busy, r, &mut ok) {
            chk(r, &mut ok, &format!("{}: ran", kind.name), false, e);
        }
        if let Some(e) = gpu.removed() {
            return Err(format!("{}: device removed: {e}", kind.name));
        }
        r.say(format!(
            "verdict {}: {} (heap in {})",
            kind.name,
            if ok { "every basic check passes" } else { "fails" },
            match in_pc[k] {
                Some(true) => "PC memory",
                Some(false) => "card memory",
                None => "? (the system did not answer)",
            }
        ));
        if ok {
            cost(gpu, kind, o, r)?;
            if in_pc[k] != Some(false) {
                good.push(*kind);
            }
        }
    }
    r.check("a heap kind in PC memory passes every basic check", !good.is_empty(), good.iter().map(|k| k.name).collect::<Vec<_>>().join(", "));
    for round in 0..o.soak_rounds {
        if good.is_empty() {
            break;
        }
        soak(gpu, o, &copier, &busy, &good[round as usize % good.len()], round, r)?;
    }
    Ok(())
}

/// Where each kind's heap lives, by the system's count: `Some(true)` PC memory, `Some(false)` card
/// memory, `None` not known.
fn place(gpu: &Gpu, r: &mut Report) -> R<Vec<Option<bool>>> {
    let size = 256 * MIB;
    let chunk: Vec<u32> = (0..(1u32 << 20)).map(|i| pattern(0x3C, i)).collect();
    let mut out = Vec::new();
    let delta = |a: (u64, u64), b: (u64, u64)| {
        ((b.0 as i64 - a.0 as i64) / MIB as i64, (b.1 as i64 - a.1 as i64) / MIB as i64)
    };
    {
        let before = usage(gpu);
        let h = gpu.card_heap(size)?;
        let after = usage(gpu);
        match (before, after) {
            (Some(a), Some(b)) => {
                let (l, n) = delta(a, b);
                r.say(format!("where: default (card) heap of 256 MiB: card memory {l:+} MiB, PC memory {n:+} MiB"));
            }
            _ => r.say("where: the system does not answer for memory use"),
        }
        drop(h);
    }
    for kind in kinds() {
        let before = usage(gpu);
        let t = Instant::now();
        let h = match PcHeap::new(gpu, &kind, size) {
            Ok(h) => h,
            Err(e) => {
                r.say(format!("where: {}: {e}", kind.name));
                out.push(None);
                continue;
            }
        };
        let made_ms = t.elapsed().as_secs_f64() * 1e3;
        let t = Instant::now();
        for k in 0..size / (4 * MIB) {
            h.write(k * 4 * MIB, &chunk);
        }
        let write_s = t.elapsed().as_secs_f64();
        let after = usage(gpu);
        let at = match (before, after) {
            (Some(a), Some(b)) => {
                let (l, n) = delta(a, b);
                r.say(format!(
                    "where: {} heap of 256 MiB (made in {made_ms:.1} ms, CPU-written at {:.1} GB/s): card memory {l:+} MiB, PC memory {n:+} MiB",
                    kind.name,
                    size as f64 / write_s / 1e9
                ));
                if l >= 192 {
                    Some(false)
                } else if n >= 192 {
                    Some(true)
                } else {
                    None
                }
            }
            _ => None,
        };
        out.push(at);
        drop(h);
    }
    Ok(out)
}

/// The basic checks for one PC kind. `ok` falls with any failed check.
fn basics(gpu: &Gpu, kind: &Kind, copier: &Program, busy: &Busy, r: &mut Report, ok: &mut bool) -> R<()> {
    let n = kind.name;
    let pc = PcHeap::new(gpu, kind, 64 * TILE)?;
    let pc2 = PcHeap::new(gpu, kind, 64 * TILE)?;
    let card = gpu.card_heap(64 * TILE)?;
    let vsize = 64 * GIB;
    let m = gpu.reserved(vsize)?;
    let base = (vsize / TILE / 2) as u32;
    let at = |tile: u32| u64::from(base + tile) * TILE;
    // Mirror tiles base+0..32: runs of 8, card / PC / card / PC (card heap tiles 0..8, 8..16; PC heap
    // tiles 0..8, 8..16); base+40 aliases PC heap tile 3.
    for k in 0..4u32 {
        let b = Bind { at: base + 8 * k, heap_tile: (k / 2) * 8, count: 8 };
        if k % 2 == 0 { gpu.map_tiles(&m, &card, &[b]) } else { gpu.map_tiles(&m, &pc.heap, &[b]) }
    }
    gpu.map_tiles(&m, &pc.heap, &[Bind { at: base + 40, heap_tile: 3, count: 1 }]);
    let span = 32 * TW;
    let mut want: Vec<u32> = (0..span as u32).map(|i| pattern(0x31, i)).collect();
    // The PC runs by CPU stores into the heap; the card runs by copies through the mirror.
    for k in [1usize, 3] {
        pc.write((k as u64 / 2) * 8 * TILE, &want[8 * k * TW..8 * (k + 1) * TW]);
    }
    for k in [0usize, 2] {
        fill(gpu, &m, at(8 * k as u32), &want[8 * k * TW..8 * (k + 1) * TW])?;
    }
    let (bad, what) = compare(&copy_out(gpu, &m, at(0), span)?, &want);
    chk(r, ok, &format!("{n}: CPU-written PC tiles beside card tiles, copied out through the mirror"), bad == 0, what);
    gpu.raw_srv(0, &m, at(0), span as u64 * 4);
    let (bad, what) = compare(&read_by_shader(gpu, copier, span as u32)?, &want);
    chk(r, ok, &format!("{n}: the same 32 tiles read by a shader through one view across the seams"), bad == 0, what);
    // A view starting 4 KiB before a card -> PC seam and ending 4 KiB after the next PC -> card seam.
    let from = 8 * TW - 1024;
    gpu.raw_srv(0, &m, at(0) + from as u64 * 4, (8 * TW + 2048) as u64 * 4);
    let (bad, what) = compare(&read_by_shader(gpu, copier, (8 * TW + 2048) as u32)?, &want[from..from + 8 * TW + 2048]);
    chk(r, ok, &format!("{n}: a view off the tile grid across two seams"), bad == 0, what);
    let (bad, what) = compare(&copy_out(gpu, &m, at(40), TW)?, &want[11 * TW..12 * TW]);
    chk(r, ok, &format!("{n}: alias (a second mirror tile on PC heap tile 3)"), bad == 0, what);

    // CPU writes seen by the card at the next submission: 32 rounds over PC run 1 (mirror tiles 8..16).
    let run1 = 8 * TW..16 * TW;
    let mut rng = Rng::new(0x3A2A);
    let (mut seen_bad, mut first) = (0usize, String::new());
    for round in 0..32u32 {
        busy.submit(gpu)?; // card work queued ahead
        let off = rng.below((8 * TW - 1024) as u64) as usize;
        let lone = [rng.below(8 * TW as u64) as usize, rng.below(8 * TW as u64) as usize];
        let run: Vec<u32> = (0..1024).map(|i| pattern(0x40 + round, i)).collect();
        let write = |want: &mut Vec<u32>| {
            want[run1.start + off..run1.start + off + 1024].copy_from_slice(&run);
            pc.write(off as u64 * 4, &run);
            for (j, &d) in lone.iter().enumerate() {
                let w = round << 16 | j as u32 | 0xA000_0000;
                want[run1.start + d] = w;
                pc.write(d as u64 * 4, &[w]);
            }
        };
        let words = 8 * TW as u32;
        let out = gpu.card_buffer(u64::from(words) * 4)?;
        gpu.raw_srv(0, &m, at(8), u64::from(words) * 4);
        gpu.raw_uav(1, &out, 0, u64::from(words) * 4);
        let rb = gpu.readback(u64::from(words) * 4)?;
        // Even rounds: the CPU writes before the list is recorded. Odd rounds: the list is recorded
        // first and the CPU writes before it is submitted (the title's lists, the harvest after).
        if round % 2 == 0 {
            write(&mut want);
        }
        gpu.submit(|l| {
            gpu.dispatch(l, copier, 0, words / GROUP);
            // SAFETY: live resources.
            unsafe {
                l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                l.CopyBufferRegion(&rb, 0, &out, 0, u64::from(words) * 4);
            }
            if round % 2 == 1 {
                write(&mut want);
            }
            Ok(())
        })?;
        gpu.wait(LIMIT)?;
        let (b, what) = compare(&gpu.read(&rb, 0, words as usize)?, &want[run1.clone()]);
        if b > 0 && first.is_empty() {
            first = format!("round {round}: {what}");
        }
        seen_bad += b;
    }
    chk(
        r,
        ok,
        &format!("{n}: CPU writes seen by the card at the next submission (32 rounds, card work ahead, half recorded before the write)"),
        seen_bad == 0,
        if first.is_empty() { "all rounds right".to_string() } else { first },
    );

    // Card writes into PC tiles (run 3, mirror tiles 24..32), seen by the CPU and by a copy.
    let words = 8 * TW as u32;
    let src_data: Vec<u32> = (0..words).map(|i| pattern(0x77, i)).collect();
    let src = gpu.card_buffer(u64::from(words) * 4)?;
    fill(gpu, &src, 0, &src_data)?;
    gpu.raw_srv(300, &src, 0, u64::from(words) * 4);
    gpu.raw_uav(301, &m, at(24), u64::from(words) * 4);
    gpu.run(LIMIT, |l| {
        gpu.dispatch(l, copier, 300, words / GROUP);
        Ok(())
    })?;
    let (bad, what) = compare(&pc.read(8 * TILE, words as usize), &src_data);
    chk(r, ok, &format!("{n}: a shader's stores into PC tiles through the mirror, read by the CPU"), bad == 0, what);
    let (bad, what) = compare(&copy_out(gpu, &m, at(24), words as usize)?, &src_data);
    chk(r, ok, &format!("{n}: the same, copied out through the mirror"), bad == 0, what);
    want[24 * TW..32 * TW].copy_from_slice(&src_data);

    // Rebinding run 1 (mirror tiles 8..16).
    let pc_run1 = want[run1.clone()].to_vec();
    gpu.map_tiles(&m, &card, &[Bind { at: base + 8, heap_tile: 16, count: 8 }]);
    let card_data: Vec<u32> = (0..words).map(|i| pattern(0x52, i)).collect();
    fill(gpu, &m, at(8), &card_data)?;
    let (bad, what) = compare(&copy_out(gpu, &m, at(8), words as usize)?, &card_data);
    chk(r, ok, &format!("{n}: rebind PC -> card tiles"), bad == 0, what);
    gpu.map_tiles(&m, &pc.heap, &[Bind { at: base + 8, heap_tile: 0, count: 8 }]);
    let (bad, what) = compare(&copy_out(gpu, &m, at(8), words as usize)?, &pc_run1);
    chk(r, ok, &format!("{n}: rebind card -> the same PC tiles (their bytes kept)"), bad == 0, what);
    let pc2_data: Vec<u32> = (0..words).map(|i| pattern(0x53, i)).collect();
    pc2.write(0, &pc2_data);
    gpu.map_tiles(&m, &pc2.heap, &[Bind { at: base + 8, heap_tile: 0, count: 8 }]);
    let (bad, what) = compare(&copy_out(gpu, &m, at(8), words as usize)?, &pc2_data);
    chk(r, ok, &format!("{n}: rebind to a second PC heap"), bad == 0, what);
    gpu.raw_srv(0, &m, at(8), u64::from(words) * 4);
    let (bad, what) = compare(&read_by_shader(gpu, copier, words)?, &pc2_data);
    chk(r, ok, &format!("{n}: the same, read by a shader"), bad == 0, what);
    unmap(gpu, &m, &pc.heap, base + 8, 8);
    let got = copy_out(gpu, &m, at(8), words as usize)?;
    r.say(format!("record: {n}: unmapped tiles copy out {} of {words} dwords as zero", got.iter().filter(|&&w| w == 0).count()));
    chk(r, ok, &format!("{n}: unmap: the device stays"), gpu.removed().is_none(), "device present");
    gpu.map_tiles(&m, &pc.heap, &[Bind { at: base + 8, heap_tile: 0, count: 8 }]);
    let (bad, what) = compare(&copy_out(gpu, &m, at(0), span)?, &want);
    chk(r, ok, &format!("{n}: rebound to the first PC heap: all 32 tiles right"), bad == 0, what);
    drop(m);
    gpu.wait(LIMIT)?;
    Ok(())
}

/// A shader read of `n` dwords through the view at slot 0 (stored at slot 1's buffer, copied out).
fn read_by_shader(gpu: &Gpu, copier: &Program, n: u32) -> R<Vec<u32>> {
    super::probe(gpu, copier, 0, n)
}

/// `n` dwords of a buffer a shader wrote, copied out.
fn uav_out(gpu: &Gpu, out: &ID3D12Resource, n: usize) -> R<Vec<u32>> {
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

/// Median card ms of `reps` dispatches of `prog` (table at `table`), after three warm-up ones.
fn time(gpu: &Gpu, prog: &Program, table: u32, groups: u32, reps: u32, out: &ID3D12Resource) -> R<(f64, f64, f64)> {
    let rb = gpu.readback(u64::from(reps + 4) * 8)?;
    gpu.run(LIMIT, |l| {
        gpu.timestamp(l, 0);
        for k in 0..reps + 3 {
            gpu.dispatch(l, prog, table, groups);
            // SAFETY: live resource.
            unsafe { l.ResourceBarrier(&[uav_barrier(out)]) };
            gpu.timestamp(l, k + 1);
        }
        gpu.resolve_timestamps(l, reps + 4, &rb);
        Ok(())
    })?;
    let ts = gpu.read(&rb, 0, (reps as usize + 4) * 2)?;
    let ts: Vec<u64> = ts.chunks(2).map(|c| u64::from(c[0]) | u64::from(c[1]) << 32).collect();
    let mut ms: Vec<f64> = (3..reps as usize + 3).map(|k| gpu.ms(ts[k + 1] - ts[k])).collect();
    let med = median(&mut ms);
    Ok((med, ms[0], ms[ms.len() - 1]))
}

/// The card's read cost from PC tiles against card tiles, a half-and-half mix and the fallback.
fn cost(gpu: &Gpu, kind: &Kind, o: &Options, r: &mut Report) -> R<()> {
    let n = kind.name;
    let ws = 256 * MIB;
    let tiles = (ws / TILE) as u32;
    let chunk: Vec<u32> = (0..(1u32 << 20)).map(|i| pattern(0x5A, i)).collect();
    let card_heap = gpu.card_heap(ws)?;
    let pc = PcHeap::new(gpu, kind, ws)?;
    let vsize = 64 * GIB;
    let start = (vsize / TILE * 3 / 8) as u32;
    let base = u64::from(start) * TILE;
    let card_tiles = gpu.reserved(vsize)?;
    gpu.map_tiles(&card_tiles, &card_heap, &[Bind { at: start, heap_tile: 0, count: tiles }]);
    let pc_tiles = gpu.reserved(vsize)?;
    gpu.map_tiles(&pc_tiles, &pc.heap, &[Bind { at: start, heap_tile: 0, count: tiles }]);
    // Half and half: 1 MiB runs (16 tiles) alternating card / PC, tile i on heap tile i of either.
    let mixed = gpu.reserved(vsize)?;
    let card_runs: Vec<Bind> = (0..tiles / 16).filter(|j| j % 2 == 0).map(|j| Bind { at: start + 16 * j, heap_tile: 16 * j, count: 16 }).collect();
    let pc_runs: Vec<Bind> = (0..tiles / 16).filter(|j| j % 2 == 1).map(|j| Bind { at: start + 16 * j, heap_tile: 16 * j, count: 16 }).collect();
    for c in card_runs.chunks(64) {
        gpu.map_tiles(&mixed, &card_heap, c);
    }
    for c in pc_runs.chunks(64) {
        gpu.map_tiles(&mixed, &pc.heap, c);
    }
    // The same bytes in both heaps: the card's by copies, the PC heap's by CPU stores (timed).
    let up = gpu.upload(&chunk)?;
    gpu.run(LIMIT, |l| {
        for k in 0..ws / (4 * MIB) {
            // SAFETY: in range.
            unsafe { l.CopyBufferRegion(&card_tiles, base + k * 4 * MIB, &up, 0, 4 * MIB) };
        }
        Ok(())
    })?;
    let t = Instant::now();
    for k in 0..ws / (4 * MIB) {
        pc.write(k * 4 * MIB, &chunk);
    }
    let cpu_gbs = ws as f64 / t.elapsed().as_secs_f64() / 1e9;
    let t = Instant::now();
    let mut acc = 0u32;
    for k in 0..16 {
        acc ^= pc.read(k * 4 * MIB, 1 << 20)[k as usize];
    }
    let cpu_read_gbs = (64 * MIB) as f64 / t.elapsed().as_secs_f64() / 1e9;
    r.say(format!("cost: {n}: CPU writes into the heap {cpu_gbs:.1} GB/s, CPU reads {cpu_read_gbs:.2} GB/s (check {acc:#x})"));
    let shapes: [(&str, &ID3D12Resource, u64); 4] = [
        ("card tiles", &card_tiles, base),
        ("PC tiles", &pc_tiles, base),
        ("half card / half PC tiles, 1 MiB runs", &mixed, base),
        ("fallback: buffer placed over the PC heap", &pc.whole, 0),
    ];
    let reps = o.reps.max(4);
    // Streaming: `sum` over 128 MiB (coalesced 16-byte loads).
    let stream = 128 * MIB;
    let groups = (stream / SUM_GROUP_BYTES) as u32;
    let prog = gpu.program(&sum())?;
    let out_bytes = u64::from(groups) * 64 * 4;
    let out = gpu.card_buffer(out_bytes)?;
    let mut first = Vec::new();
    let mut base_ms = 0.0;
    for (k, &(name, buf, b0)) in shapes.iter().enumerate() {
        gpu.raw_srv(0, buf, b0, stream);
        gpu.raw_uav(1, &out, 0, out_bytes);
        let (med, lo, hi) = time(gpu, &prog, 0, groups, reps, &out)?;
        if k == 0 {
            base_ms = med;
        }
        r.say(format!(
            "cost: {n}: streaming 128 MiB, {name}: median {med:.3} ms ({:.1} GB/s), range {lo:.3}-{hi:.3}, x{:.1} of card tiles",
            stream as f64 / med / 1e6,
            med / base_ms
        ));
        let sums = uav_out(gpu, &out, 4096)?;
        if k == 0 {
            first = sums;
        } else {
            let (bad, what) = compare(&sums, &first);
            r.check(&format!("cost: {n}: streaming, {name}: same sums as card tiles"), bad == 0, what);
        }
    }
    // Random: one dependent dword load per thread over the 256 MiB.
    let g = 32_768u32;
    let count = g * GROUP;
    let mut rng = Rng::new(0x9C);
    let index: Vec<u32> = (0..count).map(|_| (rng.below(u64::from(tiles)) * TILE + rng.below(TILE / 4) * 4) as u32).collect();
    let idx = gpu.card_buffer(u64::from(count) * 4)?;
    fill(gpu, &idx, 0, &index)?;
    let gout = gpu.card_buffer(u64::from(count) * 4)?;
    let gprog = gpu.program(&gather())?;
    let want: Vec<u32> = index.iter().map(|&b| chunk[((b as u64) % (4 * MIB)) as usize / 4]).collect();
    for (k, &(name, buf, b0)) in shapes.iter().enumerate() {
        gpu.raw_srv(200, buf, b0, ws);
        gpu.raw_uav(201, &gout, 0, u64::from(count) * 4);
        gpu.raw_srv(202, &idx, 0, u64::from(count) * 4);
        let (med, lo, hi) = time(gpu, &gprog, 200, g, reps, &gout)?;
        if k == 0 {
            base_ms = med;
        }
        r.say(format!(
            "cost: {n}: random reads over 256 MiB, {name}: median {med:.3} ms for {count} dependent loads ({:.0} ns a load amortised), range {lo:.3}-{hi:.3}, x{:.1} of card tiles",
            med * 1e6 / f64::from(count),
            med / base_ms
        ));
        let (bad, what) = compare(&uav_out(gpu, &gout, count as usize)?, &want);
        r.check(&format!("cost: {n}: random reads, {name}: right dwords"), bad == 0, what);
    }
    drop((card_tiles, pc_tiles, mixed));
    gpu.wait(LIMIT)?;
    Ok(())
}

/// One soak region.
struct Region {
    at: u32,
    tiles: u32,
    tag: u32,
    /// PC heap (index into the PC heaps) or card heap (index into the card heaps).
    pc: bool,
    heap: usize,
    heap_tile: u32,
}

/// Heaps of one side with a cursor.
struct Side {
    card: Vec<ID3D12Heap>,
    pc: Vec<PcHeap>,
    next: u32,
}

impl Side {
    /// Room for `tiles` more tiles on the current heap, a new one when it is full.
    fn take(&mut self, gpu: &Gpu, kind: Option<&Kind>, tiles: u32) -> R<(usize, u32)> {
        let have = match kind {
            Some(_) => self.pc.len(),
            None => self.card.len(),
        };
        if have == 0 || self.next + tiles > HEAP_TILES {
            match kind {
                Some(k) => self.pc.push(PcHeap::new(gpu, k, u64::from(HEAP_TILES) * TILE)?),
                None => self.card.push(gpu.card_heap(u64::from(HEAP_TILES) * TILE)?),
            }
            self.next = 0;
        }
        let at = self.next;
        self.next += tiles;
        Ok((if kind.is_some() { self.pc.len() } else { self.card.len() } - 1, at))
    }
}

fn stamp(g: &Region) -> Vec<u32> {
    (0..STAMP as u32).map(|i| pattern(0, i) ^ g.tag).collect()
}

/// Stamps `regions` (PC ones by CPU stores into their heap, card ones by one list of copies).
fn put_stamps(gpu: &Gpu, m: &ID3D12Resource, pcs: &[PcHeap], regions: &[&Region]) -> R<()> {
    let card: Vec<&&Region> = regions.iter().filter(|g| !g.pc).collect();
    for g in regions.iter().filter(|g| g.pc) {
        pcs[g.heap].write(u64::from(g.heap_tile) * TILE, &stamp(g));
    }
    if card.is_empty() {
        return Ok(());
    }
    let all: Vec<u32> = card.iter().flat_map(|g| stamp(g)).collect();
    let up = gpu.upload(&all)?;
    gpu.run(LIMIT, |l| {
        for (k, g) in card.iter().enumerate() {
            // SAFETY: in range.
            unsafe { l.CopyBufferRegion(m, u64::from(g.at) * TILE, &up, (k * STAMP * 4) as u64, (STAMP * 4) as u64) };
        }
        Ok(())
    })
}

/// Every region's stamp copied out through the mirror and compared.
fn verify(gpu: &Gpu, m: &ID3D12Resource, regions: &[&Region]) -> R<(usize, String)> {
    if regions.is_empty() {
        return Ok((0, String::new()));
    }
    let rb = gpu.readback((regions.len() * STAMP * 4) as u64)?;
    gpu.run(LIMIT, |l| {
        for (k, g) in regions.iter().enumerate() {
            // SAFETY: in range.
            unsafe { l.CopyBufferRegion(&rb, (k * STAMP * 4) as u64, m, u64::from(g.at) * TILE, (STAMP * 4) as u64) };
        }
        Ok(())
    })?;
    let got = gpu.read(&rb, 0, regions.len() * STAMP)?;
    let want: Vec<u32> = regions.iter().flat_map(|g| stamp(g)).collect();
    Ok(compare(&got, &want))
}

fn soak(gpu: &Gpu, o: &Options, copier: &Program, busy: &Busy, kind: &Kind, round: u32, r: &mut Report) -> R<()> {
    let label = format!("soak round {round} ({})", kind.name);
    let vsize = 64 * GIB;
    let mirror_tiles = (vsize / TILE) as u32;
    let target = u64::from(o.soak_gib) * GIB / TILE;
    let mut rng = Rng::new(0xFACE ^ u64::from(round) << 8);
    let m = gpu.reserved(vsize)?;
    let mut used = vec![false; mirror_tiles as usize];
    let mut cards = Side { card: Vec::new(), pc: Vec::new(), next: 0 };
    let mut pcs = Side { card: Vec::new(), pc: Vec::new(), next: 0 };
    let mut regions: Vec<Region> = Vec::new();
    let (mut bound, mut pc_tiles, mut bursts, mut calls) = (0u64, 0u64, 0u32, 0u32);
    let (mut bind_ms_sum, mut bind_ms_max) = (0f64, 0f64);
    let (mut bad_total, mut first_bad) = (0usize, String::new());
    let start = Instant::now();
    let mut note = |bad: usize, what: String, at: String, total: &mut usize| {
        if bad > 0 && first_bad.is_empty() {
            first_bad = format!("{at}: {what}");
        }
        *total += bad;
    };
    while bound < target {
        busy.submit(gpu)?;
        let first = regions.len();
        let t = Instant::now();
        for c in 0..o.burst_calls {
            let pc = c % 2 == 1;
            let counts: Vec<u32> = (0..REGIONS_PER_CALL).map(|_| 1 + rng.below(u64::from(MAX_REGION_TILES)) as u32).collect();
            let side = if pc { &mut pcs } else { &mut cards };
            let (heap, mut cur) = side.take(gpu, pc.then_some(kind), counts.iter().sum())?;
            let mut binds = Vec::with_capacity(REGIONS_PER_CALL);
            for tiles in counts {
                let at = loop {
                    let at = rng.below(u64::from(mirror_tiles - tiles)) as u32;
                    if !used[at as usize..(at + tiles) as usize].iter().any(|&u| u) {
                        break at;
                    }
                };
                used[at as usize..(at + tiles) as usize].fill(true);
                binds.push(Bind { at, heap_tile: cur, count: tiles });
                regions.push(Region { at, tiles, tag: rng.next() as u32, pc, heap, heap_tile: cur });
                cur += tiles;
                bound += u64::from(tiles);
                if pc {
                    pc_tiles += u64::from(tiles);
                }
            }
            if pc {
                gpu.map_tiles(&m, &pcs.pc[heap].heap, &binds);
            } else {
                gpu.map_tiles(&m, &cards.card[heap], &binds);
            }
            calls += 1;
        }
        let ms = t.elapsed().as_secs_f64() * 1e3;
        bind_ms_sum += ms;
        bind_ms_max = bind_ms_max.max(ms);
        bursts += 1;
        let new: Vec<&Region> = regions[first..].iter().collect();
        put_stamps(gpu, &m, &pcs.pc, &new)?;
        let (bad, what) = verify(gpu, &m, &new)?;
        note(bad, what, format!("burst {bursts}"), &mut bad_total);
        for k in 0..4 {
            let g = new[rng.below(new.len() as u64) as usize];
            gpu.raw_srv(0, &m, u64::from(g.at) * TILE, (STAMP * 4) as u64);
            let (bad, what) = compare(&read_by_shader(gpu, copier, STAMP as u32)?, &stamp(g));
            note(bad, what, format!("burst {bursts} shader probe {k} ({})", if g.pc { "PC" } else { "card" }), &mut bad_total);
        }
        if let Some(e) = gpu.removed() {
            return Err(format!("{label}: device removed in burst {bursts}: {e}"));
        }
    }
    // Rebind a quarter of the regions to the other side, in bursts behind card work.
    let chosen: Vec<usize> = (0..regions.len()).filter(|_| rng.below(4) == 0).collect();
    let mut rebinds = 0u32;
    let t_re = Instant::now();
    for group in chosen.chunks(o.burst_calls.max(1) as usize) {
        busy.submit(gpu)?;
        for &i in group {
            let to_pc = !regions[i].pc;
            let tiles = regions[i].tiles;
            let side = if to_pc { &mut pcs } else { &mut cards };
            let (heap, at) = side.take(gpu, to_pc.then_some(kind), tiles)?;
            let g = &mut regions[i];
            g.pc = to_pc;
            g.heap = heap;
            g.heap_tile = at;
            g.tag = rng.next() as u32;
            let b = [Bind { at: g.at, heap_tile: at, count: tiles }];
            if to_pc {
                gpu.map_tiles(&m, &pcs.pc[heap].heap, &b);
                pc_tiles += u64::from(tiles);
            } else {
                gpu.map_tiles(&m, &cards.card[heap], &b);
            }
            rebinds += 1;
        }
        let moved: Vec<&Region> = group.iter().map(|&i| &regions[i]).collect();
        put_stamps(gpu, &m, &pcs.pc, &moved)?;
        let (bad, what) = verify(gpu, &m, &moved)?;
        note(bad, what, "rebind burst".into(), &mut bad_total);
        if let Some(e) = gpu.removed() {
            return Err(format!("{label}: device removed while rebinding: {e}"));
        }
    }
    let re_s = t_re.elapsed().as_secs_f64();
    let all: Vec<&Region> = regions.iter().collect();
    let (bad, what) = verify(gpu, &m, &all)?;
    note(bad, what, "end of round".into(), &mut bad_total);
    let on_pc = regions.iter().filter(|g| g.pc).count();
    r.say(format!(
        "{label}: {} regions, {bound} tiles ({:.2} GiB; {:.2} GiB bound from {} PC heaps, {} card heaps), {bursts} bursts of {} calls ({calls} calls), \
         binds {:.1} ms mean {bind_ms_max:.1} max a burst; {rebinds} regions rebound to the other side in {re_s:.1} s ({on_pc} on PC tiles at the end); {:.1} s",
        regions.len(),
        bound as f64 * TILE as f64 / GIB as f64,
        pc_tiles as f64 * TILE as f64 / GIB as f64,
        pcs.pc.len(),
        cards.card.len(),
        o.burst_calls,
        bind_ms_sum / f64::from(bursts.max(1)),
        start.elapsed().as_secs_f64()
    ));
    r.check(
        &format!("{label}: stamps after each burst, after each rebind burst and at the end"),
        bad_total == 0,
        if first_bad.is_empty() { format!("{} regions right", regions.len()) } else { first_bad },
    );
    drop(m);
    drop(cards);
    drop(pcs);
    gpu.wait(LIMIT)?;
    Ok(())
}
