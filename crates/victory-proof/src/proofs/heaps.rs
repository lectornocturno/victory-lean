//! Descriptor heaps (`victory-gpu2::descriptor`, session 2.6) on the real host stack: a title-sized
//! view heap (a million slots of 32 bytes) in write-watched synthetic title memory, written by the
//! title's own view methods and by records copied as bytes, brought to the host heap by the diff
//! worker at each harvest, and read back by translated shaders through the host heap. No title
//! data.
//!
//! Tests: `api_views`, `byte_copies`, `constants`, `strides`, `speed` (the exit: 14 k byte-copied
//! slots a frame synced in < 1 ms, off the submit thread).

use std::time::{Duration, Instant};

use victory_gpu2::descriptor::{harness, record};
use victory_gpu2::memory::card::{self, Card};
use victory_gpu2::memory::{harvested, landed, locate, make_resident, request_harvest, take_harvest, title_memory_allocated};
use victory_shader::native::ResourceType;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Memory::*;

use super::{LIMIT, Options, Rng, compare, copy_out, median, pattern};
use crate::Report;
use crate::gpu::{Gpu, Program, R};
use crate::program::{CONSTANT_DWORDS, GROUP, Read, constants, copy};

const MIB: usize = 1 << 20;
const WRITE_WATCH: u32 = 0x0020_0000;
/// Slots of the title-sized heap.
const SLOTS: u32 = 1_000_000;
const STEP: u64 = 32;
/// Data and output regions.
const DATA: usize = 16 * MIB;
const OUT: usize = 4 * MIB;
/// Dwords read per probed slot.
const N: u32 = 256;

struct Bed {
    card: &'static Card,
    heap: u64,
    heap_bytes: usize,
    data: usize,
    out: usize,
    copy: Program,
}

pub fn run(gpu: &Gpu, o: &Options) -> Report {
    let mut r = Report::new("heaps");
    let bed = match setup(gpu) {
        Ok(b) => b,
        Err(e) => {
            r.check("setup", false, e);
            return r;
        }
    };
    let tests: [(&str, fn(&Gpu, &Bed, &Options, &mut Report) -> R<()>); 6] =
        [("watch", watch), ("api_views", api_views), ("byte_copies", byte_copies), ("constants", constants_test), ("strides", strides), ("speed", speed)];
    for (name, f) in tests {
        if let Err(e) = f(gpu, &bed, o, &mut r) {
            r.check(name, false, e);
        }
        if let Some(e) = gpu.removed() {
            r.check(name, false, format!("device removed: {e}"));
            return r;
        }
    }
    let k = harness::kinds();
    r.say(format!(
        "slots made by kind: none {} constants {} constants off 256 {} buffers {} raw off 16 {} structured off stride {} textures {} samplers {} refused {}",
        k[0], k[1], k[2], k[3], k[4], k[5], k[6], k[7], k[8]
    ));
    r
}

fn setup(gpu: &Gpu) -> R<Bed> {
    let card = card::init(&gpu.dev, &gpu.queue, 1 << 30)?;
    let data = watched(DATA)?;
    for i in 0..(DATA / 4) as u32 {
        // SAFETY: memory the test made.
        unsafe { ((data + 4 * i as usize) as *mut u32).write_volatile(pattern(0xD0, i)) };
    }
    let out = watched(OUT)?;
    let heap_memory = watched(SLOTS as usize * STEP as usize)?;
    let heap = harness::heap(0, SLOTS, heap_memory as u64).ok_or("heap not made")?;
    let copy = gpu.program(&copy(Read::Raw))?;
    // The first harvest brings everything bound so far up, and makes the host heap.
    cycle(gpu, None, |_| Ok(()))?;
    Ok(Bed { card, heap, heap_bytes: SLOTS as usize * STEP as usize, data, out, copy })
}

/// Write-watched title memory, told to the spine and bound.
fn watched(bytes: usize) -> R<usize> {
    // SAFETY: a fresh allocation.
    let p = unsafe { VirtualAlloc(None, bytes, MEM_RESERVE | MEM_COMMIT | VIRTUAL_ALLOCATION_TYPE(WRITE_WATCH), PAGE_READWRITE) };
    if p.is_null() {
        return Err("VirtualAlloc (write watch) failed".into());
    }
    title_memory_allocated(p as usize, bytes);
    if !make_resident(p as u64, bytes as u64) {
        return Err("make_resident refused".into());
    }
    Ok(p as usize)
}

fn slot(bed: &Bed, index: u32) -> u64 {
    bed.heap + u64::from(index) * STEP
}

/// Raw buffer view descriptions (host layouts) of `dwords` from dword `first`.
fn raw_srv(first: u64, dwords: u32) -> [u32; 10] {
    [1, 1, 0x1688, 0, first as u32, (first >> 32) as u32, dwords, 0, 1, 0]
}
fn raw_uav(first: u64, dwords: u32) -> [u32; 10] {
    [1, 1, first as u32, (first >> 32) as u32, dwords, 0, 0, 0, 1, 0]
}

/// A raw view of `N` dwords of the data region from byte `offset`, at slot `index`.
fn data_view(bed: &Bed, index: u32, offset: u64) {
    harness::placed_buffer(slot(bed, index), false, bed.data as u64, DATA as u64, raw_srv(offset / 4, N));
}

/// A raw UAV of the output region at `k * N` dwords, at slot `index`.
fn out_view(bed: &Bed, index: u32, k: u32) {
    harness::placed_buffer(slot(bed, index), true, bed.out as u64, OUT as u64, raw_uav(u64::from(k * N), N));
}

/// One batch: harvest (waited for; the diff worker runs inside it), the sync lists, then `f` (with
/// the host heap of `bed` bound), wait, landing. Returns the harvest's wall time.
fn cycle(gpu: &Gpu, bed: Option<&Bed>, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R<()>) -> R<Duration> {
    let e = request_harvest();
    let start = Instant::now();
    while !harvested(e) {
        if start.elapsed() > Duration::from_secs(10) {
            return Err("harvest not done in 10 s".into());
        }
        std::thread::yield_now();
    }
    let took = start.elapsed();
    let h = take_harvest(e).ok_or("harvest not handed over")?;
    gpu.execute(&h.work.host);
    let heap = match bed {
        Some(b) => Some(harness::host(b.heap).ok_or("no host heap")?.0),
        None => None,
    };
    gpu.run(LIMIT, |l| {
        if let Some(heap) = &heap {
            // SAFETY: a live heap.
            unsafe { l.SetDescriptorHeaps(&[Some(heap.clone())]) };
        }
        f(l)
    })?;
    landed(e);
    Ok(took)
}

/// A dispatch of `prog` with its table at slot `table` of the bound host heap.
fn dispatch(l: &ID3D12GraphicsCommandList, prog: &Program, table: u32, groups: u32) {
    let mut ud = vec![0u32; prog.shader.user_data_dwords().max(1) as usize];
    for u in &prog.shader.user_data {
        ud[u.index as usize] = table * STEP as u32;
    }
    // SAFETY: live objects; the constants are copied at record time.
    unsafe {
        l.SetComputeRootSignature(&prog.root);
        l.SetPipelineState(&prog.pso);
        l.SetComputeRoot32BitConstants(0, ud.len() as u32, ud.as_ptr().cast(), 0);
        l.Dispatch(groups, 1, 1);
    }
}

/// The output region's `k`-th block of `n` dwords, from the mirror.
fn out_block(gpu: &Gpu, bed: &Bed, k: u32, n: u32) -> R<Vec<u32>> {
    let m = locate(bed.out as u64, OUT as u64).ok_or("output not mirrored")?;
    copy_out(gpu, bed.card.mirror(), m.offset + u64::from(k * N) * 4, n as usize)
}

fn data_at(offset: u64, n: u32) -> Vec<u32> {
    (0..n).map(|i| pattern(0xD0, (offset / 4) as u32 + i)).collect()
}

/// Reads `N` dwords through each table of `tables` (its slot and the output UAV after it) into
/// output block `k` = position, in one batch.
fn read_tables(gpu: &Gpu, bed: &Bed, tables: &[u32]) -> R<Vec<Vec<u32>>> {
    cycle(gpu, Some(bed), |l| {
        for &t in tables {
            dispatch(l, &bed.copy, t, N.div_ceil(GROUP));
        }
        Ok(())
    })?;
    (0..tables.len() as u32).map(|k| out_block(gpu, bed, k, N)).collect()
}

// ---- Tests ----

/// What the spine sees of the heap: write-watched pages after a harvest with no writes, and page-copy
/// bytes of harvests with none and with one record written (for the record: the sync compares what
/// the harvest hands it).
fn watch(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    use victory_gpu2::budget::{Counter, total};
    let pages = || -> usize {
        let mut found = vec![std::ptr::null_mut(); bed.heap_bytes / 4096];
        let (mut n, mut g) = (found.len(), 0u32);
        // SAFETY: plain query (no reset) into our buffer.
        let rc = unsafe { GetWriteWatch(0, bed.heap as *const _, bed.heap_bytes, Some(found.as_mut_ptr()), Some(&mut n), Some(&mut g)) };
        if rc != 0 { usize::MAX } else { n }
    };
    cycle(gpu, None, |_| Ok(()))?;
    let after_quiet = pages();
    let b0 = total(Counter::PageCopyBytes);
    let d0 = harness::done();
    cycle(gpu, None, |_| Ok(()))?;
    let b1 = total(Counter::PageCopyBytes);
    let d1 = harness::done();
    // SAFETY: a slot of the heap.
    unsafe { std::ptr::copy_nonoverlapping(slot(bed, 1000) as *const u8, slot(bed, 500_000) as *mut u8, STEP as usize) };
    let after_one = pages();
    cycle(gpu, None, |_| Ok(()))?;
    let b2 = total(Counter::PageCopyBytes);
    let d2 = harness::done();
    r.say(format!(
        "record: watch: heap pages write-watched after a harvest with no writes {after_quiet}, after one record written {after_one}; \
         page copy of a harvest with no writes {} bytes ({} dirty heap ranges), with one record {} bytes ({} ranges)",
        b1 - b0, d1[6] - d0[6], b2 - b1, d2[6] - d1[6]
    ));
    Ok(())
}

/// Views written by the title's view methods are made by the sync and read right through the host
/// heap, raw views off 16 included (dword loads).
fn api_views(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    let offsets = [0u64, 16, 4096 + 48, 3 * 65536 + 16, 4, 12];
    let before = harness::done();
    let mut tables = Vec::new();
    for (k, &off) in offsets.iter().enumerate() {
        let t = 100 + 2 * k as u32;
        data_view(bed, t, off);
        out_view(bed, t + 1, k as u32);
        tables.push(t);
    }
    let got = read_tables(gpu, bed, &tables)?;
    let after = harness::done();
    r.check("api_views: slots made by the sync from API writes", after[1] - before[1] >= 2 * offsets.len() as u64, format!("{}", after[1] - before[1]));
    for (k, &off) in offsets.iter().enumerate() {
        let (bad, what) = compare(&got[k], &data_at(off, N));
        let name = format!("api_views: raw view at data byte {off}{}, dword loads", if off % 16 != 0 { " (off 16)" } else { "" });
        r.check(&name, bad == 0, what);
    }
    Ok(())
}

/// Records copied as bytes (the title's own `memcpy`, no method) are found in the heap's dirty
/// tiles and made; a record overwritten as bytes is made again; ordinary data over a record makes
/// the slot null.
fn byte_copies(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    const K: u32 = 64;
    // Sources: API views of the data at block k.
    for k in 0..K {
        data_view(bed, 1000 + k, u64::from(k) * 1024);
    }
    cycle(gpu, None, |_| Ok(()))?;
    let dest = |k: u32| 300_000 + 2 * k * 997;
    let put = |k: u32, src: u32| {
        // SAFETY: two slots of the heap (title memory the test made): a plain CPU copy.
        unsafe { std::ptr::copy_nonoverlapping(slot(bed, 1000 + src) as *const u8, slot(bed, dest(k)) as *mut u8, STEP as usize) };
    };
    for k in 0..K {
        put(k, (k * 7 + 3) % K);
        out_view(bed, dest(k) + 1, k);
    }
    let before = harness::done();
    let tables: Vec<u32> = (0..K).map(dest).collect();
    let got = read_tables(gpu, bed, &tables)?;
    let after = harness::done();
    r.check("byte_copies: slots made from byte copies", after[2] - before[2] >= u64::from(K), format!("{} (looked at {})", after[2] - before[2], after[3] - before[3]));
    let bad: u32 = (0..K).map(|k| u32::from(compare(&got[k as usize], &data_at(u64::from((k * 7 + 3) % K) * 1024, N)).0 != 0)).sum();
    r.check("byte_copies: every copied slot shows its source's view", bad == 0, format!("{bad} of {K} wrong"));

    // Copied again over themselves, from other sources.
    for k in 0..K {
        put(k, (k * 5 + 1) % K);
    }
    let got = read_tables(gpu, bed, &tables)?;
    let bad: u32 = (0..K).map(|k| u32::from(compare(&got[k as usize], &data_at(u64::from((k * 5 + 1) % K) * 1024, N)).0 != 0)).sum();
    r.check("byte_copies: a record copied over again shows the new view", bad == 0, format!("{bad} of {K} wrong"));

    // A record copied as bytes and the same slot written by API before the harvest: the API's wins.
    put(0, 9);
    data_view(bed, dest(0), 33 * 1024);
    let got = read_tables(gpu, bed, &tables[..1])?;
    let (bad, what) = compare(&got[0], &data_at(33 * 1024, N));
    r.check("byte_copies: copied and then written by API in one batch: the API's view", bad == 0, what);

    // Ordinary data over a record: the slot is made null.
    // SAFETY: as above.
    unsafe { std::ptr::write_bytes(slot(bed, dest(1)) as *mut u8, 0x5a, STEP as usize) };
    cycle(gpu, None, |_| Ok(()))?;
    r.check("byte_copies: data over a record makes the slot null", harness::made(bed.heap, dest(1)) == Some(0), format!("{:?}", harness::made(bed.heap, dest(1))));
    Ok(())
}

/// Constant buffer views at the title's 16-byte offsets in the mirror: as constant buffer views (the
/// translator's default) and as raw views (T2's form).
fn constants_test(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    let offsets = [256u64, 16, 48, 4096 + 16 * 5];
    let read = |prog: &Program, base: u32| -> R<Vec<Vec<u32>>> {
        for (k, &off) in offsets.iter().enumerate() {
            let t = base + 2 * k as u32;
            harness::cbv(slot(bed, t), bed.data as u64 + off, 64);
            out_view(bed, t + 1, k as u32);
        }
        cycle(gpu, Some(bed), |l| {
            for k in 0..offsets.len() as u32 {
                dispatch(l, prog, base + 2 * k, 1);
            }
            Ok(())
        })?;
        (0..offsets.len() as u32).map(|k| out_block(gpu, bed, k, CONSTANT_DWORDS as u32)).collect()
    };
    let want = |off: u64| {
        let d = data_at(off, 10);
        let mut w = d[..8].to_vec();
        w.push(d[9]);
        w
    };
    let cbv = gpu.program(&constants(ResourceType::Cbv))?;
    let got = read(&cbv, 2000)?;
    for (k, &off) in offsets.iter().enumerate() {
        let (bad, what) = compare(&got[k], &want(off));
        r.check(&format!("constants: constant buffer view at data byte {off}{}", if off % 256 != 0 { " (off 256: outside D3D12's rules)" } else { "" }), bad == 0, what);
    }
    // T2's form: the translator's switch on, slots written after it (a run keeps one form).
    victory_shader::emit::set_raw_constants(true);
    let raw = gpu.program(&constants(ResourceType::Cbv));
    let got = raw.and_then(|p| read(&p, 2100));
    victory_shader::emit::set_raw_constants(false);
    let got = got?;
    for (k, &off) in offsets.iter().enumerate() {
        let (bad, what) = compare(&got[k], &want(off));
        r.check(&format!("constants: as a raw view (T2) at data byte {off}"), bad == 0, what);
    }
    Ok(())
}

/// The strides table follows the slots.
fn strides(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    use victory_shader::emit::VIEW_INTEGER;
    let t = 3000;
    // Structured, 12-byte records.
    harness::placed_buffer(slot(bed, t), false, bed.data as u64, DATA as u64, [0, 1, 0x1688, 0, 0, 0, 16, 12, 0, 0]);
    // Typed R32_UINT (42).
    harness::placed_buffer(slot(bed, t + 1), false, bed.data as u64, DATA as u64, [42, 1, 0x1688, 0, 0, 0, 16, 0, 0, 0]);
    data_view(bed, t + 2, 0);
    cycle(gpu, None, |_| Ok(()))?;
    let got = [harness::stride(bed.heap, t), harness::stride(bed.heap, t + 1), harness::stride(bed.heap, t + 2)];
    r.check("strides: structured 12, typed R32_UINT, raw", got == [Some(12), Some(4 | VIEW_INTEGER), Some(1)], format!("{got:?}"));
    harness::cbv(slot(bed, t), bed.data as u64, 256);
    cycle(gpu, None, |_| Ok(()))?;
    r.check("strides: a constant buffer view over a buffer view clears it", harness::stride(bed.heap, t) == Some(0), format!("{:?}", harness::stride(bed.heap, t)));
    Ok(())
}

/// The exit: byte-copied slots a frame, synced; and a title-like frame of API writes beside them.
fn speed(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    const SOURCES: u32 = 4096;
    const FIRST_SOURCE: u32 = 10_000;
    let mut rng = Rng::new(0x2626);
    for k in 0..SOURCES {
        let off = rng.below((DATA as u64 - u64::from(N) * 4) / 16) * 16;
        data_view(bed, FIRST_SOURCE + k, off);
    }
    cycle(gpu, None, |_| Ok(()))?;
    // Destinations away from the other tests' slots.
    let dest = |rng: &mut Rng| 100_000 + rng.below(u64::from(SLOTS) - 101_000) as u32;

    // (copies a frame, harvests a frame, API writes a frame (CBVs, placed views, copies), frames)
    // (name, copies a frame, harvests a frame, API writes a frame (CBVs, placed views, copies),
    // frames, heap tiles the frame's copies land in (0: anywhere, uniformly)). The old core's counter
    // over 164 k lines of past runs: the title changes a median of 250 heap tiles a frame (p90 427,
    // p99 619); its byte copies are clustered, not spread over the heap.
    let shapes: [(&str, u32, u32, [u32; 3], u32, u32); 6] = [
        ("14k byte copies in 250 tiles, 1 harvest a frame", 14_000, 1, [0; 3], 20, 250),
        ("14k byte copies in 250 tiles, 20 harvests a frame", 14_000, 20, [0; 3], 20, 250),
        ("14k byte copies in 620 tiles (p99), 20 harvests a frame", 14_000, 20, [0; 3], 20, 620),
        ("worst case: 14k byte copies anywhere, 1 harvest a frame", 14_000, 1, [0; 3], 20, 0),
        ("worst case: 14k byte copies anywhere, 20 harvests a frame", 14_000, 20, [0; 3], 20, 0),
        ("title-like: 14k byte copies in 250 tiles + 8.8k CBVs + 17.8k placed views + 7.5k copies, 20 harvests a frame", 14_000, 20, [8_800, 17_800, 7_500], 10, 250),
    ];
    const PER_TILE: u64 = 65536 / STEP;
    let mut last: Vec<u32> = Vec::new();
    for (name, copies, harvests, api, frames, tiles) in shapes {
        let mut sync_ms = Vec::new();
        let mut wall_ms = Vec::new();
        let mut api_ns = Vec::new();
        let mut made_bytes = 0;
        let mut made_api = 0;
        let mut split = [0u64; 5];
        for _ in 0..frames {
            let before = harness::done();
            let mut wall = Duration::ZERO;
            let mut api_time = Duration::ZERO;
            let mut api_calls = 0u64;
            last.clear();
            // This frame's tiles (clustered shapes), spread over the harvests.
            let first_tile = 100_000 / PER_TILE + 1;
            let frame_tiles: Vec<u64> = (0..tiles).map(|_| first_tile + rng.below(u64::from(SLOTS) / PER_TILE - first_tile - 1)).collect();
            for h in 0..harvests {
                let share = |n: u32| n / harvests + u32::from(h < n % harvests);
                let mine: Vec<u64> = frame_tiles.iter().copied().skip(h as usize).step_by(harvests as usize).collect();
                for _ in 0..share(copies) {
                    let s = FIRST_SOURCE + rng.below(u64::from(SOURCES)) as u32;
                    let d = if mine.is_empty() { dest(&mut rng) } else { (mine[rng.below(mine.len() as u64) as usize] * PER_TILE + rng.below(PER_TILE)) as u32 };
                    // SAFETY: two slots of the heap: the title's own byte copy.
                    unsafe { std::ptr::copy_nonoverlapping(slot(bed, s) as *const u8, slot(bed, d) as *mut u8, STEP as usize) };
                    last.push(d);
                }
                let t = Instant::now();
                // API writes land in the frame's tiles too (the old core's tile
                // counts are of every changed record, API writes included).
                let place = |rng: &mut Rng| if mine.is_empty() { dest(rng) } else { (mine[rng.below(mine.len() as u64) as usize] * PER_TILE + rng.below(PER_TILE)) as u32 };
                for _ in 0..share(api[0]) {
                    let ring = rng.below(4 * MIB as u64 / 256) * 256 + 16 * rng.below(16);
                    let d = place(&mut rng);
                    harness::cbv(slot(bed, d), bed.data as u64 + ring, 256);
                }
                for _ in 0..share(api[1]) {
                    let d = place(&mut rng);
                    data_view(bed, d, rng.below((DATA as u64 - u64::from(N) * 4) / 16) * 16);
                }
                for _ in 0..share(api[2]) {
                    let d = place(&mut rng);
                    harness::copy(slot(bed, d), slot(bed, FIRST_SOURCE + rng.below(u64::from(SOURCES)) as u32), 1);
                }
                api_time += t.elapsed();
                api_calls += u64::from(share(api[0]) + share(api[1]) + share(api[2]));
                wall += cycle(gpu, None, |_| Ok(()))?;
            }
            let after = harness::done();
            sync_ms.push((after[5] - before[5]) as f64 / 1e6);
            wall_ms.push(wall.as_secs_f64() * 1e3);
            if api_calls > 0 {
                api_ns.push(api_time.as_nanos() as f64 / api_calls as f64);
            }
            made_bytes += after[2] - before[2];
            made_api += after[1] - before[1];
            for (k, i) in [3usize, 6, 7, 8, 0].into_iter().enumerate() {
                split[k] += after[i] - before[i];
            }
        }
        let sync = median(&mut sync_ms);
        let wall = median(&mut wall_ms);
        r.say(format!(
            "speed: {name}: descriptor sync {sync:.3} ms a frame (median of {frames}; max {:.3}), harvests' wall {wall:.2} ms a frame; \
             made {:.0} from bytes and {:.0} by API a frame{}",
            sync_ms.iter().copied().fold(0.0, f64::max),
            made_bytes as f64 / f64::from(frames),
            made_api as f64 / f64::from(frames),
            if api_ns.is_empty() { String::new() } else { format!("; title thread {:.0} ns a view call", median(&mut api_ns)) }
        ));
        let f = f64::from(frames);
        r.say(format!(
            "speed:   per frame: syncs {:.0}, dirty heap ranges {:.0}, slots looked at {:.0}; thread time of all sync threads: comparing {:.3} ms, making {:.3} ms",
            split[4] as f64 / f,
            split[1] as f64 / f,
            split[0] as f64 / f,
            split[2] as f64 / 1e6 / f,
            split[3] as f64 / 1e6 / f
        ));
        if copies == 14_000 && api == [0; 3] {
            // (Slots must have been made: a sync that made nothing proves nothing.)
            let per_frame = made_bytes as f64 / f64::from(frames);
            r.check(
                &format!("speed: exit, {name}: synced in < 1 ms a frame"),
                sync < 1.0 && per_frame > 0.9 * f64::from(copies),
                format!("{sync:.3} ms, {per_frame:.0} slots made from bytes a frame"),
            );
        }
    }
    // Every byte-copied slot of the last frame was made from its record.
    let wrong = last.iter().filter(|&&d| {
        // SAFETY: a slot of the heap.
        let w = unsafe { (slot(bed, d) as *const [u32; 3]).read_unaligned() };
        harness::made(bed.heap, d) != Some(record::key_of(w))
    });
    let wrong = wrong.count();
    r.check("speed: every slot of the last frame was made from the record it holds", wrong == 0, format!("{wrong} of {}", last.len()));
    Ok(())
}
