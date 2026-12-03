//! Descriptor heaps (`victory-gpu2::descriptor`, session 2.6) on the real host stack: a title-sized
//! view heap (a million slots of 32 bytes) in write-watched synthetic title memory, written by the
//! title's own view methods and by records copied as bytes, brought to the host heap by the diff
//! worker at each harvest, and read back by translated shaders through the host heap. No title
//! data.
//!
//! Tests: `api_views`, `byte_copies`, `constants`, `strides`, `speed` (the exit: 14 k byte-copied
//! slots a frame synced in < 1 ms, off the submit thread); and, from session 2.8b, `shown` (a null
//! is never left where a view belongs, and a null a slot already shows is not written again) and
//! `house` (a frame shaped like the title's house scene, against the 1 ms line: it may fail); and,
//! with the pre-rounds (the harvest worker's early descriptor rounds between harvests), `pre_rounds`
//! (a record made early and written again, records written while pre-rounds run, a harvest asked
//! for behind a pre-round, slots by API) and `house_pre` (the house frame with its records written
//! over a few milliseconds before each of three submissions, as the title writes them).
//!
//! Pre-rounds are off in the game by default (`VICTORY_HEAP_PRE_US`). `speed` and `house` turn
//! them off whatever the environment says (they time the harvests' syncs, and want the slots made
//! by those syncs); `pre_rounds` and `house_pre` turn them on; the other cases hold either way.
//! `pre_rounds`' case of a harvest asked for behind a pre-round fails if none ever came behind one.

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
    let tests: [(&str, fn(&Gpu, &Bed, &Options, &mut Report) -> R<()>); 11] = [
        ("watch", watch),
        ("api_views", api_views),
        ("byte_copies", byte_copies),
        ("constants", constants_test),
        ("strides", strides),
        ("speed", speed),
        ("shown", shown),
        ("house", house),
        // (The pre-rounds' own cases: after every case that was there before.)
        ("pre_rounds", pre_rounds),
        ("house_pre", house_pre),
        // (D2: a title heap of the title's own size, folded into the card's largest.)
        ("folded", folded),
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
    // The six shapes time the harvests' syncs, as in sessions 2.6 and 2.8: pre-rounds are off
    // here whatever the environment says (they are the game's default off, too). Slots a
    // pre-round made would count as made while their time is on no clock these checks read.
    // (Takes effect at the worker's next wake: the harvest below, before any timed frame.)
    let _pre = PreRounds::off();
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
        let pre0 = harness::pre();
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
        let pre1 = harness::pre();
        r.say(format!("speed:   {}", pre_said(&pre0, &pre1, f)));
        if copies == 14_000 && api == [0; 3] {
            // (Slots must have been made: a sync that made nothing proves nothing. Made by the
            // timed syncs: pre-rounds are off here, and a slot one made all the same (before the
            // switch took effect) is not counted. Strict: that count holds slots by API too.)
            let early = pre1[7] - pre0[7];
            let per_frame = made_bytes.saturating_sub(early) as f64 / f64::from(frames);
            r.check(
                &format!("speed: exit, {name}: synced in < 1 ms a frame"),
                sync < 1.0 && per_frame > 0.9 * f64::from(copies),
                format!("{sync:.3} ms, {per_frame:.0} slots made from bytes a frame by the harvests' syncs ({early} made by pre-rounds over the case, left out)"),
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
/// check is against the exit's 1 ms a frame of what the batches pay, and may fail. Pre-rounds
/// are off (whatever the environment says): the slots the check wants made are the harvests'
/// syncs' own, the ones the gate's time is of (`house_pre` is the case with pre-rounds).
fn house(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    // (The switch takes effect at the worker's next wake: the first harvest of the warm-up frames.)
    let _pre = PreRounds::off();
    house_frames(gpu, bed, r, false)
}

/// The house frame as the title writes it, with the pre-rounds on (whatever the environment says):
/// the frame's records come in three submissions, each written over about 4 ms before its harvest
/// (sixteen slices with a pause between), and the other 25 harvests of the frame carry nothing.
/// The same checks as `house` on every slot; what the batches pay and what the pre-rounds took.
fn house_pre(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    if harness::texture_views() {
        r.say("house_pre: texture views are on: no pre-rounds run; the frame's numbers are the harvests' alone");
    }
    let _pre = PreRounds::on();
    house_frames(gpu, bed, r, true)
}

/// Pre-rounds on for a case (at the environment's wait, or 1 ms if it turns them off) or off for
/// it, and as they were when it ends.
struct PreRounds(u64);

impl PreRounds {
    /// No pre-rounds in this case (the cases that time the harvests' syncs alone).
    fn off() -> PreRounds {
        PreRounds(harness::set_pre_us(0))
    }

    fn on() -> PreRounds {
        let was = harness::set_pre_us(1000);
        if was != 0 {
            harness::set_pre_us(was);
        }
        PreRounds(was)
    }
}

impl Drop for PreRounds {
    fn drop(&mut self) {
        harness::set_pre_us(self.0);
    }
}

/// What the pre-rounds did between two readings of `harness::pre`, per frame of `frames`.
fn pre_said(a: &[u64; 12], b: &[u64; 12], frames: f64) -> String {
    let d = |i: usize| (b[i] - a[i]) as f64 / frames;
    format!(
        "pre-rounds a frame {:.1} ({:.1} with nothing dirty, {:.1} with work), their wall {:.3} ms ({:.3} ms of it the empty ones: the idle worker's own cost), \
         a harvest asked for behind one {:.2} times ({:.2} behind one with work), waited {:.3} ms (counted in what the batches pay); slots made early {:.0} \
         (heap_pre_slots: not in heap_sync_slots), records looked at early {:.0}, left to a later round {:.0}, slots by API put back {:.0}",
        d(0),
        d(1),
        d(6),
        d(2) / 1e6,
        d(3) / 1e6,
        d(4),
        d(11),
        d(5) / 1e6,
        d(7),
        d(8),
        d(9),
        d(10)
    )
}

/// [`house`] (`spread` false: every harvest of the frame carries its share, written at once) or
/// [`house_pre`] (`spread`).
fn house_frames(gpu: &Gpu, bed: &Bed, r: &mut Report, spread: bool) -> R<()> {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let name = if spread { "house_pre" } else { "house" };
    // (`spread`) The harvests that carry the frame's records, the slices each one's records are
    // written in and the pause between two slices.
    const HEAVY: u32 = 3;
    const SLICES: u32 = 16;
    const PAUSE: Duration = Duration::from_micros(250);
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
    let pre0 = std::cell::Cell::new(harness::pre());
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
                if frame == WARM {
                    pre0.set(harness::pre());
                }
                let frame_tiles: Vec<u64> = (0..TILES).map(|_| rng.below(POOL_TILES)).collect();
                let mut next_fresh = 0;
                for h in 0..HARVESTS {
                    // (`spread`: harvests 0, 9 and 18 carry a third of the frame each; the rest nothing.)
                    let heavy = h % (HARVESTS / HEAVY) == 0 && h / (HARVESTS / HEAVY) < HEAVY;
                    let (parts, k) = if spread { (HEAVY, h / (HARVESTS / HEAVY)) } else { (HARVESTS, h) };
                    let share = |n: u32| if spread && !heavy { 0 } else { n / parts + u32::from(k < n % parts) };
                    let mine: Vec<u64> = frame_tiles.iter().copied().skip(k as usize).step_by(parts as usize).collect();
                    if spread && !heavy {
                        wall += cycle(gpu, None, |_| Ok(()))?;
                        continue;
                    }
                    // (`spread`) A pause after each slice of this harvest's records.
                    let slice = ((share(SEEN) + share(TEXTURE) + share(fresh) + share(NONE) + share(API)) / SLICES).max(1);
                    let mut written = 0u32;
                    let mut pace = || {
                        written += 1;
                        if spread && written.is_multiple_of(slice) {
                            let pause = Instant::now();
                            while pause.elapsed() < PAUSE {
                                std::hint::spin_loop();
                            }
                        }
                    };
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
                        pace();
                    }
                    for _ in 0..share(TEXTURE) {
                        let from = st(SOURCES + rng.below(u64::from(TEXTURES)) as u32);
                        view(&mut live, &mut rng, from);
                        pace();
                    }
                    for _ in 0..share(fresh) {
                        view(&mut live, &mut rng, st(SOURCES + TEXTURES + next_fresh));
                        next_fresh += 1;
                        pace();
                    }
                    // No view: data over a slot that showed a view (table scratch cleared or reused for data).
                    for _ in 0..share(NONE) {
                        let (tile, anywhere) = place(&mut rng);
                        let l = &mut live[tile as usize];
                        let d = if l.is_empty() { anywhere } else { l.swap_remove(rng.below(l.len() as u64) as usize) };
                        // SAFETY: a slot of the heap.
                        unsafe { std::ptr::write_bytes(slot(bed, d) as *mut u8, 0x5a, STEP as usize) };
                        pace();
                    }
                    for k in 0..share(API) {
                        let (_, d) = place(&mut rng);
                        match k % 3 {
                            0 => harness::cbv(slot(bed, d), any_constant(&mut rng), 256),
                            1 => data_view(bed, d, any_offset(&mut rng)),
                            _ => harness::copy(slot(bed, d), st(rng.below(u64::from(SOURCES)) as u32), 1),
                        }
                        pace();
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
    let pre1 = harness::pre();
    // The writer has stopped: what it and the last frame wrote is brought in by one more harvest
    // (two: an API write of the last harvest's own window is the next one's).
    cycle(gpu, None, |_| Ok(()))?;
    cycle(gpu, None, |_| Ok(()))?;
    let f = f64::from(FRAMES);
    let copies = SEEN + NONE + TEXTURE + fresh;
    let made = sums[2] as f64 / f;
    let (gate, sync, wall) = (median(&mut gate_ms), median(&mut sync_ms), median(&mut wall_ms));
    let how = if spread {
        format!("{HARVESTS} harvests a frame of which {HEAVY} carry the records, each written over {SLICES} slices with {} us between", PAUSE.as_micros())
    } else {
        format!("{HARVESTS} harvests a frame")
    };
    r.say(format!(
        "{name}: {copies} byte-copied records a frame ({SEEN} seen before, {NONE} no view, {TEXTURE} textures{}, {BUFFERS} + {CONSTANTS} first sights) + {API} by API, \
         {TILES} tiles, {how}, a writer thread beside ({:.0} records a frame): what the batches pay (gate) {gate:.3} ms a frame \
         (median of {FRAMES}; max {:.3}), the syncs' own wall {sync:.3} ms, harvests' wall {wall:.2} ms",
        if textures { " (views off)" } else { " (texture views ON: buffer views stand in)" },
        writer_writes as f64 / f,
        gate_ms.iter().copied().fold(0.0, f64::max),
    ));
    r.say(format!(
        "{name}:   per frame: syncs {:.0}, slots made from bytes {made:.0} (of {:.0} looked at) and {:.0} by API, null writes left out {:.0}, dirty heap ranges {:.0}, \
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
    r.say(format!("{name}:   {}", pre_said(&pre0.get(), &pre1, f)));
    r.check(
        &format!("{name}: exit, a house-shaped frame: the batches pay < 1 ms a frame for the descriptor sync"),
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
    r.check(
        &format!("{name}: every slot of the tiles written (the writer thread's too) was made from the record it holds"),
        wrong == 0,
        format!("{wrong} of {checked} (first {first:?})"),
    );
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
    r.check(&format!("{name}: records copied from the key cache read their source's data"), bad == 0, format!("{bad} of {PROBES} wrong"));
    Ok(())
}

/// Waits until `done()` (at most `limit`): whether it came.
fn until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    true
}

/// The pre-rounds on the real stack (the harvest worker's own, at their real pace): what a
/// pre-round makes is in place before any harvest; a record written again after it is made again
/// by the harvest; records written **while** pre-rounds run end made from what they hold; a
/// harvest asked for behind a pre-round is not kept waiting long and misses nothing; slots written
/// by API are taken by a pre-round or by the harvest. Every check on what a slot holds is made
/// after a harvest, whatever the pre-rounds' timing was.
fn pre_rounds(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    const PER_TILE: u64 = 65536 / STEP;
    // Tiles 430 to 461 of the heap's 488 (written before by the speed and house cases, and synced:
    // every slot here is checked against the record it holds, whoever wrote it).
    const TILE0: u64 = 430;
    const SOURCES: u32 = 64;
    if harness::texture_views() {
        r.say("pre_rounds: texture views are on: no pre-rounds run (they are the harvest's alone then); the case is left out");
        return Ok(());
    }
    let _pre = PreRounds::on();
    let stage = staging(SOURCES)?;
    let st = |i: u32| stage + u64::from(i) * STEP;
    let at = |k: u32| u64::from(k) * 1024;
    for k in 0..SOURCES {
        harness::placed_buffer(st(k), false, bed.data as u64, DATA as u64, raw_srv(at(k) / 4, N));
    }
    let base = (TILE0 * PER_TILE) as u32;
    let key = |index: u32| {
        // SAFETY: a slot of the heap.
        record::key_of(unsafe { (slot(bed, index) as *const [u32; 3]).read_unaligned() })
    };
    let made = |index: u32| harness::made(bed.heap, index) == Some(key(index));
    // (A harvest, so that the worker is awake to the pre-rounds' wait and the tiles are quiet.)
    cycle(gpu, None, |_| Ok(()))?;
    let pre0 = harness::pre();

    // 1. A record written: a pre-round makes it, with no harvest asked for.
    let (s, t) = (base + 10, base + 20);
    // (Each is read alone: output block 0.)
    out_view(bed, s + 1, 0);
    out_view(bed, t + 1, 0);
    cycle(gpu, None, |_| Ok(()))?;
    let syncs = harness::done()[0];
    copy_record(bed, st(3), s);
    let early = until(Duration::from_millis(500), || made(s));
    r.check(
        "pre_rounds: a record written is made by a pre-round, before any harvest is asked for",
        early && harness::done()[0] == syncs,
        format!("made early {early}, harvests' syncs meanwhile {}, pre-rounds with work {}", harness::done()[0] - syncs, harness::pre()[6] - pre0[6]),
    );
    // Written again before the harvest (a pre-round may or may not come between): the harvest's
    // batch reads the new record's data.
    copy_record(bed, st(4), s);
    let got = read_tables(gpu, bed, &[s])?;
    let (bad, what) = compare(&got[0], &data_at(at(4), N));
    r.check("pre_rounds: written again after a pre-round made it: the harvest's batch reads the new record", bad == 0 && made(s), what);
    // And once more with no time for a pre-round between the write and the harvest.
    copy_record(bed, st(5), s);
    until(Duration::from_millis(500), || made(s));
    copy_record(bed, st(6), s);
    let got = read_tables(gpu, bed, &[s])?;
    let (bad, what) = compare(&got[0], &data_at(at(6), N));
    r.check("pre_rounds: made early, written again at once, harvested: the batch reads the last record", bad == 0 && made(s), what);

    // 2. Records written while pre-rounds run: a writer thread rewrites a block of slots over
    // and over (several pre-rounds come and go meanwhile, with no harvest), stops, and the
    // harvest that follows leaves every slot made from the record it holds. Many times.
    const BLOCK: u32 = 3 * PER_TILE as u32;
    const BURSTS: u32 = 40;
    let block = base + PER_TILE as u32;
    let (mut wrong, mut wrong_read, mut rewrites) = (0u64, 0u32, 0u64);
    let mut during = 0u64;
    for burst in 0..BURSTS {
        let stop = AtomicBool::new(false);
        let writes = AtomicU64::new(0);
        let before = harness::pre()[6];
        let last = std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let mut rng = Rng::new(0x9e_0000 + u64::from(burst));
                let mut last = 0;
                while !stop.load(Ordering::Relaxed) {
                    // (A run of slots in a row, then one anywhere: both shapes of the title's writes.)
                    let first = rng.below(u64::from(BLOCK) - 64) as u32;
                    for i in 0..48 {
                        copy_record(bed, st(rng.below(u64::from(SOURCES)) as u32), block + first + i);
                    }
                    last = rng.below(u64::from(SOURCES)) as u32;
                    // (The probed slot: rewritten in every pass, so some pre-round reads it mid-flight.)
                    copy_record(bed, st(last), t);
                    writes.fetch_add(49, Ordering::Relaxed);
                }
                last
            });
            // (Long enough for several pre-rounds at 1 ms.)
            std::thread::sleep(Duration::from_millis(6));
            stop.store(true, Ordering::Relaxed);
            writer.join().unwrap_or(0)
        });
        during += harness::pre()[6] - before;
        rewrites += writes.load(Ordering::Relaxed);
        // The harvest after the writer's last write: its batch reads the probed slot's last record.
        let got = read_tables(gpu, bed, &[t])?;
        wrong_read += u32::from(compare(&got[0], &data_at(at(last), N)).0 != 0);
        wrong += (0..BLOCK).filter(|&i| !made(block + i)).count() as u64 + u64::from(!made(t));
    }
    r.check(
        "pre_rounds: records rewritten while pre-rounds run: after the harvest every slot is made from the record it holds",
        wrong == 0 && during > 0,
        format!("{wrong} wrong of {} slots over {BURSTS} bursts ({rewrites} records written, {during} pre-rounds with work meanwhile)", u64::from(BLOCK + 1) * u64::from(BURSTS)),
    );
    r.check("pre_rounds: and the batch reads the last record written to the probed slot", wrong_read == 0, format!("{wrong_read} of {BURSTS} wrong"));

    // 3. A harvest asked for while a pre-round has work: a large block is written at once, a
    // pre-round begins on it, and the harvest is asked for a moment later. Nothing is missed.
    const BIG: u32 = 24 * PER_TILE as u32;
    let big = base + 8 * PER_TILE as u32;
    let mut rng = Rng::new(0x9e_b160);
    let (mut wrong, mut longest, mut ended_before) = (0u64, Duration::ZERO, 0u32);
    let behind0 = harness::pre();
    const ROUNDS: u32 = 30;
    for round in 0..ROUNDS {
        let pre = harness::pre()[6];
        for i in 0..BIG {
            copy_record(bed, st(rng.below(u64::from(SOURCES)) as u32), big + i);
        }
        // (A different moment each time, from at once to 1.5 ms after the last write: the worker's
        // pre-round begins within a millisecond of its last work, so some of these harvests are
        // asked for while it runs. `pre`: how many had begun and ended before.)
        let spin = Instant::now();
        while spin.elapsed() < Duration::from_micros(u64::from(round) * 50) {
            std::hint::spin_loop();
        }
        ended_before += u32::from(harness::pre()[6] != pre);
        longest = longest.max(cycle(gpu, None, |_| Ok(()))?);
        wrong += (0..BIG).filter(|&i| !made(big + i)).count() as u64;
    }
    // The case proves nothing unless a harvest did come behind a pre-round with work (`pre()[11]`:
    // asked for by the time that round's jobs had ended). If the moments above all missed, it is
    // aimed: the block is written, and the harvest is asked for the instant a pre-round's jobs are
    // seen under way. The same check of every slot after each.
    const AIMED: u32 = 100;
    let mut aimed = 0;
    while harness::pre()[11] == behind0[11] && aimed < AIMED {
        aimed += 1;
        for i in 0..BIG {
            copy_record(bed, st(rng.below(u64::from(SOURCES)) as u32), big + i);
        }
        let spin = Instant::now();
        while !harness::pre_working() && spin.elapsed() < Duration::from_millis(5) {
            std::hint::spin_loop();
        }
        longest = longest.max(cycle(gpu, None, |_| Ok(()))?);
        wrong += (0..BIG).filter(|&i| !made(big + i)).count() as u64;
    }
    let behind1 = harness::pre();
    // (Not exercised is a failure, not a pass: no harvest behind a pre-round with work, no proof.)
    let exercised = behind1[11] - behind0[11];
    r.check(
        "pre_rounds: a harvest asked for while a pre-round works: every slot is made from its record after it",
        wrong == 0 && exercised > 0,
        format!(
            "{wrong} wrong of {} slots; a harvest came behind a pre-round with work {exercised} times{} ({} times behind any pre-round, of {ROUNDS} rounds at \
             set moments and {aimed} aimed ones; {ended_before} times a pre-round with work had ended before) \
             and waited {:.3} ms in all (longest harvest {:.3} ms); records left to the harvest {}",
            u64::from(BIG) * u64::from(ROUNDS + aimed),
            if exercised == 0 { " (NOT EXERCISED: the case proved nothing, and fails)" } else { "" },
            behind1[4] - behind0[4],
            (behind1[5] - behind0[5]) as f64 / 1e6,
            longest.as_secs_f64() * 1e3,
            behind1[9] - behind0[9]
        ),
    );

    // 4. Slots written by API: made by a pre-round with no harvest, and by API again right before
    // the harvest (the API's last write is what the batch reads).
    let (a, b) = (base + 30, base + 40);
    out_view(bed, a + 1, 0);
    out_view(bed, b + 1, 1);
    cycle(gpu, None, |_| Ok(()))?;
    let by_api = harness::done()[1];
    data_view(bed, a, at(7));
    harness::copy(slot(bed, b), st(8), 1);
    let early = until(Duration::from_millis(500), || made(a) && made(b));
    // (Counted "by API" unless a pre-round read the record between its write and its mark: then
    // the byte compare made it.)
    r.check("pre_rounds: slots written by API are made by a pre-round", early, format!("made early {early}, slots made by API meanwhile {}", harness::done()[1] - by_api));
    data_view(bed, a, at(9));
    harness::copy(slot(bed, b), st(10), 1);
    let got = read_tables(gpu, bed, &[a, b])?;
    let bad = u32::from(compare(&got[0], &data_at(at(9), N)).0 != 0) + u32::from(compare(&got[1], &data_at(at(10), N)).0 != 0);
    r.check("pre_rounds: written by API again before the harvest: the batch reads the last views", bad == 0 && made(a) && made(b), format!("{bad} of 2 wrong"));
    // A record copied as bytes and the same slot written by API, with pre-rounds between or not: the API's.
    copy_record(bed, st(11), a);
    data_view(bed, a, at(12));
    let got = read_tables(gpu, bed, &[a])?;
    let (bad, what) = compare(&got[0], &data_at(at(12), N));
    r.check("pre_rounds: copied and then written by API: the API's view", bad == 0, what);
    r.say(format!("pre_rounds: over the case: {}", pre_said(&pre0, &harness::pre(), 1.0)));
    Ok(())
}

// ---- D2: the folded heap ----

/// The title heap the fold is for (`victory-gpu2` `descriptor::fold::TITLE_SLOTS`).
const TITLE: u32 = 1_245_184;

/// One batch with the host heap of the title heap at `heap` bound (as [`cycle`]).
fn cycle_on(gpu: &Gpu, heap: u64, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R<()>) -> R<()> {
    let e = request_harvest();
    let start = Instant::now();
    while !harvested(e) {
        if start.elapsed() > Duration::from_secs(10) {
            return Err("harvest not done in 10 s".into());
        }
        std::thread::yield_now();
    }
    let h = take_harvest(e).ok_or("harvest not handed over")?;
    gpu.execute(&h.work.host);
    let host = harness::host(heap);
    gpu.run(LIMIT, |l| {
        if let Some((heap, _)) = &host {
            // SAFETY: a live heap.
            unsafe { l.SetDescriptorHeaps(&[Some(heap.clone())]) };
        }
        f(l)
    })?;
    landed(e);
    Ok(())
}

/// A dispatch of `prog` with its table at the title handle `table`, the user words as a list
/// binding it computes them (`descriptor::table_word`: the folded base), and our own root views
/// (the strides table, the fold's alarm buffer) bound.
fn dispatch_folded(l: &ID3D12GraphicsCommandList, prog: &Program, heap: u64, table: u64, groups: u32, guard: Option<u64>) -> R<()> {
    use victory_shader::emit::{SLOT_HEAP_GUARD, SLOT_STRIDES, SLOT_TABLE_STRIDES};
    use victory_shader::native::RootType;
    let word = victory_gpu2::descriptor::table_word(table).ok_or("table outside the heaps")?;
    let mut ud = vec![0u32; prog.shader.user_data_dwords().max(1) as usize];
    for u in &prog.shader.user_data {
        ud[u.index as usize] = if u.root == RootType::Table { word } else { 0 };
    }
    let strides = harness::host(heap).and_then(|h| h.1);
    // SAFETY: live objects; the constants are copied at record time.
    unsafe {
        l.SetComputeRootSignature(&prog.root);
        l.SetPipelineState(&prog.pso);
        l.SetComputeRoot32BitConstants(0, ud.len() as u32, ud.as_ptr().cast(), 0);
        // Root views after the user data, by slot then kind (the harness's root signature,
        // `emit::host` `root_signature_for`: 0 CBV, 1 SRV, 2 UAV).
        let mut views: Vec<(u8, u8)> = prog.shader.root_srvs.iter().map(|&r| (r, 1)).chain(prog.shader.root_uavs.iter().map(|&r| (r, 2))).collect();
        views.sort_unstable();
        views.dedup();
        for (k, &(slot, kind)) in views.iter().enumerate() {
            let param = 1 + k as u32;
            match (slot, kind) {
                (SLOT_STRIDES | SLOT_TABLE_STRIDES, 1) => l.SetComputeRootShaderResourceView(param, strides.ok_or("no strides table")?),
                (SLOT_HEAP_GUARD, 2) => l.SetComputeRootUnorderedAccessView(param, guard.or_else(harness::fold_guard).ok_or("no alarm buffer")?),
                _ => return Err(format!("root view {slot} of kind {kind}")),
            }
        }
        l.Dispatch(groups, 1, 1);
    }
    Ok(())
}

/// D2: a title heap of the title's size (1,245,184 slots), folded into the card's largest host heap.
/// Views made by API and by byte copies in each piece of the fold read right through tables at their
/// folded bases and through indices a program computes; an index into a hole reads null (not the
/// view of the slot folded there) and is counted; an index past the top reads null; a view written
/// into a hole is not made and is counted; tables crossing a piece and tables starting in a hole are
/// told apart.
fn folded(gpu: &Gpu, bed: &Bed, _o: &Options, r: &mut Report) -> R<()> {
    let Some(f) = harness::fold() else {
        r.check("folded: the fold is on", false, "off (VICTORY_HEAP_FOLD=0, or the host's heap is too small)");
        return Ok(());
    };
    r.say(format!("record: folded: identity to {}, moves {:?}, holes {:?}, twin {}, sink {}, null {}", f.identity_end, f.moves, f.holes, f.twin, f.sink, f.null));
    // N2: the seam between the first two moves (a twin behind each seam).
    if f.moves[1].len == 0 {
        r.check("folded: the fold has two moves (a seam between them)", false, format!("{:?}", f.moves));
        return Ok(());
    }
    let seam = f.moves[1].from;
    let in_move0 = f.moves[0].from + 100;
    let mem = watched(TITLE as usize * STEP as usize)?;
    let heap = harness::heap(0, TITLE, mem as u64).ok_or("folded heap not made")?;
    let at = |i: u32| heap + u64::from(i) * STEP;
    let idx = watched(64 << 10)?;
    victory_shader::emit::take_fold_stats();
    // (The alarms are off by default since digest 60; this case checks them, so its program has them.)
    let no_alarms = victory_shader::emit::no_hole_alarms();
    victory_shader::emit::set_no_hole_alarms(false);
    let prog = gpu.program(&crate::program::heap_copy());
    victory_shader::emit::set_no_hole_alarms(no_alarms);
    let prog = prog?;
    // Places the translation counts a hole in (each lane that hits one adds one at each).
    let sites = { let s = victory_shader::emit::take_fold_stats(); u64::from(s[1] + s[2]) };
    r.say(format!("record: folded: the program's hole alarm sites: {sites}"));
    let place_data = |t: u32, off: u64| harness::placed_buffer(at(t), false, bed.data as u64, DATA as u64, raw_srv(off / 4, N));
    let place_out = |t: u32, k: u32| harness::placed_buffer(at(t), true, bed.out as u64, OUT as u64, raw_uav(u64::from(k * N), N));
    cycle_on(gpu, heap, |_| Ok(()))?;
    r.check("folded: the host heap is folded", harness::host_slot(heap, 1_100_000) == f.host(1_100_000) && f.host(1_100_000).is_some(), format!("{:?}", harness::host_slot(heap, 1_100_000)));

    // Tables in each piece (identity, its last chunk, the first move, the second move), by API.
    // N2: and tables across each seam whose second slot is read from the twin behind it.
    let tables = [
        (100_000u32, 0u64),
        (1_040_382, 4096),
        (1_100_000, 8192 + 16),
        (in_move0, 8192 + 16),
        (1_232_894, 3 * 65536),
        (1_240_000, 12_288),
        (f.identity_end - 1, 24_576),
        (seam - 1, 28_672),
    ];
    for (k, &(t, off)) in tables.iter().enumerate() {
        place_data(t, off);
        place_out(t + 1, 200 + k as u32);
    }
    // A record copied as bytes into the first move.
    // SAFETY: two slots of the folded heap (memory the test made).
    unsafe { std::ptr::copy_nonoverlapping(at(100_000) as *const u8, at(1_150_000) as *mut u8, STEP as usize) };
    place_out(1_150_001, 210);
    cycle_on(gpu, heap, |l| {
        for &(t, _) in &tables {
            dispatch_folded(l, &bed.copy, heap, at(t), N.div_ceil(GROUP), None)?;
        }
        dispatch_folded(l, &bed.copy, heap, at(1_150_000), N.div_ceil(GROUP), None)
    })?;
    for (k, &(t, off)) in tables.iter().enumerate() {
        let got = out_block(gpu, bed, 200 + k as u32, N)?;
        let (bad, what) = compare(&got, &data_at(off, N));
        r.check(&format!("folded: a table at title slot {t} (host {:?}) reads its view", f.host(t)), bad == 0, what);
        r.check(&format!("folded: the table at {t} is counted as neither null nor crossing"), harness::table_reads(at(t), 8) == (false, false), format!("{:?}", harness::table_reads(at(t), 8)));
    }
    let (bad, what) = compare(&out_block(gpu, bed, 210, N)?, &data_at(0, N));
    r.check("folded: a record copied as bytes into a moved slot reads its source's view", bad == 0, what);
    // N2: a record copied as bytes into the slot just past the identity seam (the key cache's copy,
    // to its own host slot and its twin): the table across the seam writes where that record says.
    // The record is the output view of the table at 1,040,382 (out block 201).
    // SAFETY: two slots of the folded heap (memory the test made).
    unsafe { std::ptr::copy_nonoverlapping(at(1_040_383) as *const u8, at(f.identity_end) as *mut u8, STEP as usize) };
    cycle_on(gpu, heap, |l| dispatch_folded(l, &bed.copy, heap, at(f.identity_end - 1), N.div_ceil(GROUP), None))?;
    let (bad, what) = compare(&out_block(gpu, bed, 201, N)?, &data_at(24_576, N));
    r.check("folded: a record copied as bytes past the identity seam is read through its twin", bad == 0, what);
    let (s0, s1) = (harness::stride(heap, 100_000), harness::stride(heap, 1_100_000));
    r.check("folded: a moved slot's strides word is at its host slot", s1.is_some() && s1 == s0, format!("{s0:?} {s1:?}"));

    // Computed indices: the program reads the heap at the byte offset in its index buffer.
    // The title slot folded onto host slot 0x30000 (in a hole: the move that lands there).
    let onto = f.moves.iter().find(|m| 0x30000u32.wrapping_sub(m.to) < m.len).ok_or("no move onto host slot 0x30000")?;
    let decoy = onto.from + (0x30000 - onto.to);
    place_data(decoy, 20_480);
    let cases: [(&str, u32, Option<u64>); 6] = [
        ("identity", 100_000, Some(0)),
        ("the first move", in_move0, Some(8192 + 16)),
        ("second move", 1_240_000, Some(12_288)),
        ("the slot folded onto 0x30000", decoy, Some(20_480)),
        ("a hole (0x30000: reads null, not the slot folded there)", 0x30000, None),
        ("past the top", TITLE + 5, None),
    ];
    for (j, &(_, t, _)) in cases.iter().enumerate() {
        // SAFETY: memory the test made, 256 bytes a case.
        unsafe { ((idx + 256 * j) as *mut u32).write_volatile(t.wrapping_mul(32)) };
        let table = 1_200_000 + 2 * j as u32;
        harness::placed_buffer(at(table), false, idx as u64, 64 << 10, raw_srv(64 * j as u64, 64));
        place_out(table + 1, 220 + j as u32);
    }
    let before = harness::fold_alarms();
    cycle_on(gpu, heap, |l| {
        for j in 0..cases.len() as u32 {
            dispatch_folded(l, &prog, heap, at(1_200_000 + 2 * j), N.div_ceil(GROUP), None)?;
        }
        Ok(())
    })?;
    let after = harness::fold_alarms();
    for (j, &(name, _, want)) in cases.iter().enumerate() {
        let got = out_block(gpu, bed, 220 + j as u32, N)?;
        let want = want.map_or_else(|| vec![0; N as usize], |off| data_at(off, N));
        let (bad, what) = compare(&got, &want);
        r.check(&format!("folded: a computed index into {name}"), bad == 0, what);
    }
    r.check(
        "folded: alarm 3 counts the lanes whose index fell into a hole (once a site), and only those",
        sites > 0 && after[2] - before[2] == u64::from(N) * sites,
        format!("{} (lanes {N} x sites {sites})", after[2] - before[2]),
    );
    // For the record: the hole case again with the alarm buffer in card memory (a default heap)
    // instead of the core's CPU-readable one, read back by a copy.
    let card_guard = gpu.card_buffer(256)?;
    // SAFETY: a live buffer.
    let va = unsafe { card_guard.GetGPUVirtualAddress() };
    cycle_on(gpu, heap, |l| dispatch_folded(l, &prog, heap, at(1_200_000 + 2 * 4), N.div_ceil(GROUP), Some(va)))?;
    let counted = copy_out(gpu, &card_guard, 0, 1)?;
    r.say(format!("record: folded: the hole case counted in a card-memory alarm buffer: {} (core's buffer: {})", counted[0], harness::fold_alarms()[2] - before[2]));

    // Alarm 1: a view written into a hole is not made (the slot folded there keeps its view).
    let a0 = harness::fold_alarms()[0];
    place_data(0x30000, 0);
    cycle_on(gpu, heap, |l| dispatch_folded(l, &prog, heap, at(1_200_000 + 2 * 3), N.div_ceil(GROUP), None))?;
    let (bad, what) = compare(&out_block(gpu, bed, 223, N)?, &data_at(20_480, N));
    r.check("folded: alarm 1 counts a view written into a hole", harness::fold_alarms()[0] > a0, format!("{}", harness::fold_alarms()[0] - a0));
    r.check("folded: the hole's view is not made over the slot folded there", bad == 0 && harness::made(heap, 0x30000) == Some(0), what);

    // Alarm 2 and null tables, as a list binding them counts them.
    let c0 = harness::fold_alarms()[1];
    // (A table's last entry at dword `8 n` reaches n slots past its first.)
    let reach = |n: u32| n * 8;
    let (within, across, seam_within, seam_across, off_top, in_hole) = (
        harness::table_reads(at(f.identity_end - 1), reach(f.twin)),
        harness::table_reads(at(f.identity_end - 1), reach(f.twin + 1)),
        harness::table_reads(at(seam - 1), reach(f.twin)),
        harness::table_reads(at(seam - 1), reach(f.twin + 1)),
        harness::table_reads(at(TITLE - 1), 8),
        harness::table_reads(at(0x30000), 8),
    );
    r.check("folded: a table across the identity piece's end, within its twin, does not cross", within == (false, false), format!("{within:?}"));
    r.check("folded: a table past the identity piece's twin crosses", across == (false, true), format!("{across:?}"));
    r.check("folded: a table across the seam between the moves, within its twin, does not cross", seam_within == (false, false), format!("{seam_within:?}"));
    r.check("folded: a table past that seam's twin crosses", seam_across == (false, true), format!("{seam_across:?}"));
    r.check("folded: a table running off the top crosses", off_top == (false, true), format!("{off_top:?}"));
    r.check("folded: a table starting in a hole reads null", in_hole == (true, false), format!("{in_hole:?}"));
    r.check("folded: alarm 2 counted the three crossings", harness::fold_alarms()[1] - c0 == 3, format!("{}", harness::fold_alarms()[1] - c0));
    // The twins' strides words: a slot past a seam has its word at its own host slot and its twin.
    for t in [f.identity_end + 1, seam + 1] {
        place_data(t, 0);
    }
    cycle_on(gpu, heap, |_| Ok(()))?;
    for t in [f.identity_end + 1, seam + 1] {
        let [own, twin] = harness::stride_slots(heap, t);
        r.check(&format!("folded: title slot {t}'s strides word at its host slot and its twin"), own.is_some() && own == twin, format!("{own:?} {twin:?}"));
    }
    r.check(
        "folded: a table in a hole binds at the null slot",
        victory_gpu2::descriptor::table_word(at(0x30000)) == Some(f.null * STEP as u32),
        format!("{:?}", victory_gpu2::descriptor::table_word(at(0x30000))),
    );
    Ok(())
}
