//! Descriptor heaps (`victory-gpu2::descriptor`, session 2.6) on the real host stack: a title-sized
//! view heap (a million slots of 32 bytes) in write-watched synthetic title memory, written by the
//! title's own view methods and by records copied as bytes, brought to the host heap by the diff
//! worker at each harvest, and read back by translated shaders through the host heap. No title
//! data.
//!
//! Tests: `api_views`, `byte_copies`, `constants`, `strides`, `speed` (the exit: 14 k byte-copied
//! slots a frame synced in < 1 ms, off the submit thread); and, from session 2.8b, `shown` (a null
//! is never left where a view belongs, and a null a slot already shows is not written again) and
//! `house` (a frame shaped like the title's house scene, against the 1 ms line: it may fail).

use std::time::{Duration, Instant};

use victory_gpu2::descriptor::{harness, record, view_faults};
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
    // (The two cases of session 2.8b come last: nothing they do can stand in front of the others.)
    let tests: [(&str, fn(&Gpu, &Bed, &Options, &mut Report) -> R<()>); 8] = [
        ("watch", watch),
        ("api_views", api_views),
        ("byte_copies", byte_copies),
        ("constants", constants_test),
        ("strides", strides),
        ("speed", speed),
        ("shown", shown),
        ("house", house),
    ];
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

// ---- Session 2.8b: the shown-state of slots, and a frame shaped like the house ----

/// Plain memory the spine does not know (a staging heap's records; memory no view can be made of).
fn plain(bytes: usize) -> R<usize> {
    // SAFETY: a fresh allocation.
    let p = unsafe { VirtualAlloc(None, bytes, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    if p.is_null() {
        return Err("VirtualAlloc failed".into());
    }
    Ok(p as usize)
}

/// A staging heap of `slots` records (not read by shaders, so never synced): its first record.
fn staging(slots: u32) -> R<u64> {
    let memory = plain(slots as usize * STEP as usize)?;
    harness::staging_heap(slots, memory as u64).ok_or_else(|| "staging heap not made".into())
}

/// The title's own byte copy of one record: staging slot `from` (an address) over slot `to` of the heap.
fn copy_record(bed: &Bed, from: u64, to: u32) {
    // SAFETY: a record of the staging heap and a slot of the heap, both the test's memory.
    unsafe { std::ptr::copy_nonoverlapping(from as *const u8, slot(bed, to) as *mut u8, STEP as usize) };
}

/// What a slot shows after a null: a view copied over a null of any kind is written again, a null
/// over a view is written, and a null the slot already shows is left alone (the judges' case: a
/// cached view, then an unmirrored record, then the same cached view again).
fn shown(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    let stage = staging(64)?;
    let st = |i: u64| stage + i * STEP;
    const AT: u64 = 5 * 1024;
    // Record 0: a view of the data. Record 1: a view of memory the spine does not know (its slots
    // are left null: unmirrored). Record 2: a 2D texture view (texture views off: the null view).
    harness::placed_buffer(st(0), false, bed.data as u64, DATA as u64, raw_srv(AT / 4, N));
    let stray = plain(65536)?;
    harness::placed_buffer(st(1), false, stray as u64, 65536, raw_srv(0, N));
    harness::placed_texture(st(2), false, 0x10_0000, 4);
    // Two slots nothing else uses, each followed by the output view its table writes.
    let (s, t) = (60_000u32, 60_010u32);
    out_view(bed, s + 1, 0);
    out_view(bed, t + 1, 0);
    let want = data_at(AT, N);
    let read = |r: &mut Report, table: u32, what: &str, want: &[u32]| -> R<()> {
        let got = read_tables(gpu, bed, &[table])?;
        let (bad, detail) = compare(&got[0], want);
        r.check(&format!("shown: {what}"), bad == 0, detail);
        Ok(())
    };
    let key = |index: u32| {
        // SAFETY: a slot of the heap.
        record::key_of(unsafe { (slot(bed, index) as *const [u32; 3]).read_unaligned() })
    };
    // (Null slots are not read through: the null view is a texture view, and these tables read
    // buffers. What a null slot is, is told by the key it was made from and the sync's sets.)
    let made = |r: &mut Report, index: u32, what: &str| {
        let got = harness::made(bed.heap, index);
        r.check(&format!("shown: {what}"), got == Some(key(index)), format!("made from {got:?}, record key {:#x}", key(index)));
    };
    // First sight of the view (made once, in the key cache), then from the cache.
    copy_record(bed, st(0), s);
    read(r, s, "a view copied as bytes reads its data", &want)?;
    copy_record(bed, st(0), t);
    read(r, t, "the same record again (from the key cache) reads its data", &want)?;
    // An unmirrored record over the cached view: null. Then the same cached view again.
    let unmirrored = view_faults().0;
    copy_record(bed, st(1), s);
    cycle(gpu, None, |_| Ok(()))?;
    made(r, s, "an unmirrored record over a cached view: the slot is made from it");
    r.check("shown: and is counted unmirrored", view_faults().0 == unmirrored + 1, format!("{} unmirrored slots, {unmirrored} before", view_faults().0));
    copy_record(bed, st(0), s);
    read(r, s, "the same cached view over the unmirrored null is written again", &want)?;
    r.check("shown: and the slot is unmirrored no more", view_faults().0 == unmirrored, format!("{} unmirrored slots, {unmirrored} before", view_faults().0));
    // The unmirrored record a second time (its key is known unmirrored now), then the view.
    copy_record(bed, st(1), s);
    cycle(gpu, None, |_| Ok(()))?;
    made(r, s, "the unmirrored record again (known by its key): made from it");
    copy_record(bed, st(0), s);
    read(r, s, "and the view after it reads its data", &want)?;
    // Data over the view: null. Other data over it (still no view: nothing to make). The view again.
    // SAFETY: a slot of the heap.
    unsafe { std::ptr::write_bytes(slot(bed, s) as *mut u8, 0x5a, STEP as usize) };
    cycle(gpu, None, |_| Ok(()))?;
    made(r, s, "data over a view: the slot is null");
    // SAFETY: as above.
    unsafe { std::ptr::write_bytes(slot(bed, s) as *mut u8, 0x33, STEP as usize) };
    cycle(gpu, None, |_| Ok(()))?;
    copy_record(bed, st(0), s);
    read(r, s, "a view over a slot nulled twice is written", &want)?;
    if harness::texture_views() {
        r.say("shown: texture views are on: the texture-null cases are left out");
        return Ok(());
    }
    // A texture record (views off) over a view: the null view of its dimension. Data over that: the
    // slot shows that very null already, so nothing is written (counted). Then the view over it.
    copy_record(bed, st(2), t);
    cycle(gpu, None, |_| Ok(()))?;
    made(r, t, "a texture record (views off) over a view: made from it (a null view)");
    // SAFETY: as above.
    unsafe { std::ptr::write_bytes(slot(bed, t) as *mut u8, 0x5a, STEP as usize) };
    let before = harness::nulls_not_written();
    cycle(gpu, None, |_| Ok(()))?;
    let skipped = harness::nulls_not_written() - before;
    r.check(
        "shown: data over a slot that shows the null view already: made, with no host write",
        skipped >= 1 && harness::made(bed.heap, t) == Some(0),
        format!("{skipped} null writes left out, made {:?}", harness::made(bed.heap, t)),
    );
    copy_record(bed, st(0), t);
    read(r, t, "a view over a null that was not written again reads its data", &want)?;
    Ok(())
}

/// A frame shaped like the house (session 2.8's descriptor lines, translation off): 75-100 k
/// byte-copied slots a frame over 250-300 dirty heap tiles in 25-31 harvests, in the title's mix,
/// with a writer thread copying records into the heap while the syncs run. Honest: the speed
/// check is against the exit's 1 ms a frame of what the batches pay, and may fail.
fn house(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    const PER_TILE: u64 = 65536 / STEP;
    // Table scratch: the frame's tiles come from this pool, so slots are used again frame after frame.
    const FIRST_TILE: u64 = 60;
    const POOL_TILES: u64 = 400;
    // The writer thread's own tiles.
    const WRITER_TILE: u64 = 470;
    const WRITER_TILES: u64 = 8;
    // Records the title has made before: buffer views and constants (the key cache's hits).
    const SOURCES: u32 = 40_000;
    const TEXTURES: u32 = 2_000;
    // (per frame) copies of records seen before, records with no view, texture records, buffer views
    // and constants seen for the first time, API writes; dirty tiles and harvests a frame.
    const SEEN: u32 = 43_000;
    const NONE: u32 = 20_000;
    const TEXTURE: u32 = 9_500;
    const BUFFERS: u32 = 6_500;
    const CONSTANTS: u32 = 1_300;
    const API: u32 = 500;
    const TILES: u32 = 280;
    const HARVESTS: u32 = 28;
    const WARM: u32 = 4;
    const FRAMES: u32 = 10;
    let fresh = BUFFERS + CONSTANTS;
    let stage = staging(SOURCES + TEXTURES + fresh)?;
    let st = |i: u32| stage + u64::from(i) * STEP;
    let mut rng = Rng::new(0x28b0_0d);
    let any_offset = |rng: &mut Rng| rng.below((DATA as u64 - u64::from(N) * 4) / 16) * 16;
    let any_constant = |rng: &mut Rng| bed.data as u64 + rng.below(4 * MIB as u64 / 256) * 256 + 16 * rng.below(16);
    // The sources: three buffer views to one constant.
    for k in 0..SOURCES {
        if k % 4 == 3 {
            harness::cbv(st(k), any_constant(&mut rng), 256);
        } else {
            harness::placed_buffer(st(k), false, bed.data as u64, DATA as u64, raw_srv(any_offset(&mut rng) / 4, N));
        }
    }
    let textures = !harness::texture_views();
    for k in 0..TEXTURES {
        if textures {
            harness::placed_texture(st(SOURCES + k), k % 16 == 0, 0x10_0000 + 0x1000 * u64::from(k), [4, 4, 4, 5, 8, 9][k as usize % 6]);
        } else {
            // (Texture views are on in this run: no fake textures; buffer views stand in.)
            harness::placed_buffer(st(SOURCES + k), false, bed.data as u64, DATA as u64, raw_srv(any_offset(&mut rng) / 4, N));
        }
    }
    // Slots of each pool tile that hold a view (so "no view" lands on a slot that showed one).
    let mut live: Vec<Vec<u32>> = vec![Vec::new(); POOL_TILES as usize];
    let stop = AtomicBool::new(false);
    let writes = AtomicU64::new(0);
    let (heap, stage_at) = (bed.heap, stage);
    let mut gate_ms = Vec::new();
    let mut sync_ms = Vec::new();
    let mut wall_ms = Vec::new();
    let mut sums = [0u64; 9];
    let mut writer_writes = 0u64;
    let (mut skipped, mut wakes) = (0u64, 0u64);
    let mut cache = [0u64; 5];
    let done: R<()> = std::thread::scope(|scope| {
        // The writer: a title thread that keeps copying records into its tiles while harvests run
        // (a few thousand a frame; its slots are checked with the rest at the end).
        scope.spawn(|| {
            let mut rng = Rng::new(0x77_1234);
            while !stop.load(Ordering::Relaxed) {
                for _ in 0..4 {
                    let to = WRITER_TILE * PER_TILE + rng.below(WRITER_TILES * PER_TILE);
                    let from = stage_at + rng.below(u64::from(SOURCES)) * STEP;
                    // SAFETY: a staging record and a slot of the heap; this thread alone writes these tiles.
                    unsafe { std::ptr::copy_nonoverlapping(from as *const u8, (heap + to * STEP) as *mut u8, STEP as usize) };
                }
                writes.fetch_add(4, Ordering::Relaxed);
                let pause = Instant::now();
                while pause.elapsed() < Duration::from_micros(20) {
                    std::hint::spin_loop();
                }
            }
        });
        // (Stopped whatever happens to the frames: the scope waits for the writer.)
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _stop = Stop(&stop);
        let run = (|| -> R<()> {
            for frame in 0..WARM + FRAMES {
                let before = harness::done();
                let (sync0, skipped0, wakes0, cache0, writes0) =
                    (harness::sync_ns(), harness::nulls_not_written(), harness::pool_wakes(), harness::key_cache(), writes.load(Ordering::Relaxed));
                let mut wall = Duration::ZERO;
                // This frame's first sights: made by API in the staging heap, copied as bytes below.
                for k in 0..fresh {
                    let at = st(SOURCES + TEXTURES + k);
                    if k < BUFFERS {
                        harness::placed_buffer(at, false, bed.data as u64, DATA as u64, raw_srv(any_offset(&mut rng) / 4, N));
                    } else {
                        harness::cbv(at, any_constant(&mut rng), 256);
                    }
                }
                let frame_tiles: Vec<u64> = (0..TILES).map(|_| rng.below(POOL_TILES)).collect();
                let mut next_fresh = 0;
                for h in 0..HARVESTS {
                    let share = |n: u32| n / HARVESTS + u32::from(h < n % HARVESTS);
                    let mine: Vec<u64> = frame_tiles.iter().copied().skip(h as usize).step_by(HARVESTS as usize).collect();
                    let place = |rng: &mut Rng| {
                        let tile = mine[rng.below(mine.len() as u64) as usize];
                        (tile, ((FIRST_TILE + tile) * PER_TILE + rng.below(PER_TILE)) as u32)
                    };
                    let view = |live: &mut Vec<Vec<u32>>, rng: &mut Rng, from: u64| {
                        let (tile, d) = place(rng);
                        copy_record(bed, from, d);
                        let l = &mut live[tile as usize];
                        if l.len() >= 4096 {
                            l.drain(..2048);
                        }
                        l.push(d);
                    };
                    for _ in 0..share(SEEN) {
                        let from = st(rng.below(u64::from(SOURCES)) as u32);
                        view(&mut live, &mut rng, from);
                    }
                    for _ in 0..share(TEXTURE) {
                        let from = st(SOURCES + rng.below(u64::from(TEXTURES)) as u32);
                        view(&mut live, &mut rng, from);
                    }
                    for _ in 0..share(fresh) {
                        view(&mut live, &mut rng, st(SOURCES + TEXTURES + next_fresh));
                        next_fresh += 1;
                    }
                    // No view: data over a slot that showed a view (table scratch cleared or reused for data).
                    for _ in 0..share(NONE) {
                        let (tile, anywhere) = place(&mut rng);
                        let l = &mut live[tile as usize];
                        let d = if l.is_empty() { anywhere } else { l.swap_remove(rng.below(l.len() as u64) as usize) };
                        // SAFETY: a slot of the heap.
                        unsafe { std::ptr::write_bytes(slot(bed, d) as *mut u8, 0x5a, STEP as usize) };
                    }
                    for k in 0..share(API) {
                        let (_, d) = place(&mut rng);
                        match k % 3 {
                            0 => harness::cbv(slot(bed, d), any_constant(&mut rng), 256),
                            1 => data_view(bed, d, any_offset(&mut rng)),
                            _ => harness::copy(slot(bed, d), st(rng.below(u64::from(SOURCES)) as u32), 1),
                        }
                    }
                    wall += cycle(gpu, None, |_| Ok(()))?;
                }
                if frame < WARM {
                    continue;
                }
                let after = harness::done();
                gate_ms.push((after[5] - before[5]) as f64 / 1e6);
                sync_ms.push((harness::sync_ns() - sync0) as f64 / 1e6);
                wall_ms.push(wall.as_secs_f64() * 1e3);
                for i in 0..9 {
                    sums[i] += after[i] - before[i];
                }
                skipped += harness::nulls_not_written() - skipped0;
                wakes += harness::pool_wakes() - wakes0;
                writer_writes += writes.load(Ordering::Relaxed) - writes0;
                let c = harness::key_cache();
                for i in 0..5 {
                    cache[i] += c[i] - cache0[i];
                }
            }
            Ok(())
        })();
        run
    });
    done?;
    // The writer has stopped: what it and the last frame wrote is brought in by one more harvest
    // (two: an API write of the last harvest's own window is the next one's).
    cycle(gpu, None, |_| Ok(()))?;
    cycle(gpu, None, |_| Ok(()))?;
    let f = f64::from(FRAMES);
    let copies = SEEN + NONE + TEXTURE + fresh;
    let made = sums[2] as f64 / f;
    let (gate, sync, wall) = (median(&mut gate_ms), median(&mut sync_ms), median(&mut wall_ms));
    r.say(format!(
        "house: {copies} byte-copied records a frame ({SEEN} seen before, {NONE} no view, {TEXTURE} textures{}, {BUFFERS} + {CONSTANTS} first sights) + {API} by API, \
         {TILES} tiles, {HARVESTS} harvests a frame, a writer thread beside ({:.0} records a frame): what the batches pay (gate) {gate:.3} ms a frame \
         (median of {FRAMES}; max {:.3}), the syncs' own wall {sync:.3} ms, harvests' wall {wall:.2} ms",
        if textures { " (views off)" } else { " (texture views ON: buffer views stand in)" },
        writer_writes as f64 / f,
        gate_ms.iter().copied().fold(0.0, f64::max),
    ));
    r.say(format!(
        "house:   per frame: syncs {:.0}, slots made from bytes {made:.0} (of {:.0} looked at) and {:.0} by API, null writes left out {:.0}, dirty heap ranges {:.0}, \
         pool wakes {:.1}; thread time: comparing {:.3} ms, making {:.3} ms; key cache: view hits {:.0}, views put {:.0}, null hits {:.0}, texture-null hits {:.0}, nulls put {:.0}",
        sums[0] as f64 / f,
        sums[3] as f64 / f,
        sums[1] as f64 / f,
        skipped as f64 / f,
        sums[6] as f64 / f,
        wakes as f64 / f,
        sums[7] as f64 / 1e6 / f,
        sums[8] as f64 / 1e6 / f,
        cache[0] as f64 / f,
        cache[1] as f64 / f,
        cache[2] as f64 / f,
        cache[3] as f64 / f,
        cache[4] as f64 / f,
    ));
    // (The load must have been there: a frame that made far fewer slots proves nothing. Writes that
    // land on one slot twice in a harvest, and data over data, make one slot or none.)
    r.check(
        "house: exit, a house-shaped frame: the batches pay < 1 ms a frame for the descriptor sync",
        gate < 1.0 && made > 0.75 * f64::from(copies),
        format!("gate {gate:.3} ms, syncs' own wall {sync:.3} ms, {made:.0} slots made from bytes a frame (of {copies} records written)"),
    );
    // Every slot of every tile the case wrote (the main thread's pool and the writer's tiles) was
    // made from the record it holds now.
    let mut wrong = 0u64;
    let mut checked = 0u64;
    let mut first = None;
    for index in (FIRST_TILE * PER_TILE..(FIRST_TILE + POOL_TILES) * PER_TILE).chain(WRITER_TILE * PER_TILE..(WRITER_TILE + WRITER_TILES) * PER_TILE) {
        let index = index as u32;
        // SAFETY: a slot of the heap.
        let w = unsafe { (slot(bed, index) as *const [u32; 3]).read_unaligned() };
        checked += 1;
        if harness::made(bed.heap, index) != Some(record::key_of(w)) {
            wrong += 1;
            first.get_or_insert(index);
        }
    }
    r.check("house: every slot of the tiles written (the writer thread's too) was made from the record it holds", wrong == 0, format!("{wrong} of {checked} (first {first:?})"));
    // And what the slots show: sources copied as bytes (from the key cache by now) read their data.
    const PROBES: u32 = 32;
    let mut tables = Vec::new();
    let mut wants = Vec::new();
    for k in 0..PROBES {
        let t = 50_000 + 2 * k;
        let off = any_offset(&mut rng);
        // A record of its own in the staging heap (so its offset is known), copied twice: once
        // elsewhere (its first sight), once to the probed slot.
        let at = st(SOURCES + TEXTURES + k);
        harness::placed_buffer(at, false, bed.data as u64, DATA as u64, raw_srv(off / 4, N));
        copy_record(bed, at, 50_000 + 2 * PROBES + k);
        out_view(bed, t + 1, k);
        tables.push((t, at));
        wants.push(data_at(off, N));
    }
    cycle(gpu, None, |_| Ok(()))?;
    for &(t, at) in &tables {
        copy_record(bed, at, t);
    }
    let got = read_tables(gpu, bed, &tables.iter().map(|&(t, _)| t).collect::<Vec<_>>())?;
    let bad = (0..PROBES as usize).filter(|&k| compare(&got[k], &wants[k]).0 != 0).count();
    r.check("house: records copied from the key cache read their source's data", bad == 0, format!("{bad} of {PROBES} wrong"));
    Ok(())
}
