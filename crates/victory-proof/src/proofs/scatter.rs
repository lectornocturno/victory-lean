//! The scatter pass (`victory-gpu2::memory::scatter`) on the real host stack: masked dword stores by
//! an HLSL compute shader of ours into the real mirror through 1 GiB windows, below and above
//! 4 GiB, and the upload ring in card memory (`GPU_UPLOAD`). Session 2.8b's harness gates (digest
//! section 22, step 2). Synthetic memory only, no title data.
//!
//! The mirror's regions are placed where the cases need them: the directory's cursor is moved by
//! adding regions over reserved (never committed, never bound) address space, then a watched
//! allocation is bound there and its pattern sent up by a normal harvest. After that the proof asks
//! for no harvest: it runs its own lists and compares the mirror, read back by copies, against a
//! CPU model, every dword of every region a case can reach (so a store that lands elsewhere shows).
//!
//! Cases: `below_4g`, `above_4g` (the gate: window 4, at 4 GiB exactly), `above_8g` (windows 8 and
//! 9), `mixed_dword`, `ring_gpu_upload`, `speed`. Lines `ok`/`FAIL` are checks; lines `info` are
//! measurements and variants that do not decide the result.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use victory_gpu2::memory::card::{self, Card};
use victory_gpu2::memory::scatter::{self, Pass, Record, Target, merge};
use victory_gpu2::memory::{harvested, landed, locate, make_resident, request_harvest, take_harvest, title_memory_allocated};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Memory::*;
use windows::core::s;

use super::{LIMIT, Options, Rng, copy_out, median, pattern};
use crate::Report;
use crate::gpu::{Gpu, R, err};

const TILE: usize = 64 * 1024;
/// Dwords of a tile.
const TD: u32 = (TILE / 4) as u32;
const GIB: u64 = 1 << 30;
const WRITE_WATCH: u32 = 0x0020_0000;
/// The upload ring's size (`memory/card.rs`): both record and copy sources here are that large.
const RING: u64 = 256 << 20;
/// Tiles of a small region (8 on each side of a window boundary) and of a speed region.
const SMALL_TILES: usize = 16;
const SPEED_TILES: usize = 1200;

// The regions, in mirror order.
const R0: usize = 0;
const R1: usize = 1;
const S2: usize = 2;
const R3: usize = 3;
const S5: usize = 4;
const S6: usize = 5;
const S7: usize = 6;
const R9: usize = 7;
const S10: usize = 8;
/// Every case compares all of these, whichever it stores to.
const SMALL: [usize; 4] = [R0, R1, R3, R9];
const SPEED: [usize; 5] = [S2, S5, S6, S7, S10];

/// (name, mirror offset wanted (None: wherever the cursor is, the mirror's start), tiles).
fn layout() -> [(&'static str, Option<u64>, usize); 9] {
    let t = TILE as u64;
    [
        ("R0 (window 0, its start)", None, SMALL_TILES),
        ("R1 (across 1 GiB: windows 0 and 1)", Some(GIB - 8 * t), SMALL_TILES),
        ("S2 (window 2)", Some(2 * GIB), SPEED_TILES),
        ("R3 (across 4 GiB: windows 3 and 4)", Some(4 * GIB - 8 * t), SMALL_TILES),
        ("S5 (window 5)", Some(5 * GIB), SPEED_TILES),
        ("S6 (window 6)", Some(6 * GIB), SPEED_TILES),
        ("S7 (window 7)", Some(7 * GIB), SPEED_TILES),
        ("R9 (across 9 GiB: windows 8 and 9)", Some(9 * GIB - 8 * t), SMALL_TILES),
        ("S10 (window 10)", Some(10 * GIB), SPEED_TILES),
    ]
}

struct Region {
    name: &'static str,
    mirror: u64,
    /// What the mirror must hold, dword by dword.
    model: Vec<u32>,
}

/// A mapped buffer the card reads records and copies from.
struct Mapped {
    kind: &'static str,
    res: ID3D12Resource,
    ptr: usize,
    va: u64,
}

/// How a case reaches the mirror with the scatter shader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    /// The window's table view (`FirstElement` = window base / 4, 2^28 elements): the design.
    Table,
    /// A root view at the window's card address.
    Root,
    /// A table view of its own from the first byte of the part stored to (small `NumElements`).
    Small,
    /// A root view at the card address of the first byte of the part stored to.
    Address,
}

/// One masked store, by region.
#[derive(Clone, Copy)]
struct Rec {
    region: usize,
    dword: u32,
    mask: u8,
    data: u32,
    /// Mirror offset of the first byte of its part (where `Small` and `Address` views begin).
    part: u64,
}

/// Tiles `[first, first + tiles)` of a region.
#[derive(Clone, Copy)]
struct Part {
    region: usize,
    first: usize,
    tiles: usize,
}

struct Bed {
    card: &'static Card,
    pass: Pass,
    regions: Vec<Region>,
    /// Records and copy sources: an ordinary upload buffer (made before any `GPU_UPLOAD` one, which
    /// would move later upload heaps out of card memory), and the card-memory one once made.
    up: Mapped,
    gup: Option<Mapped>,
    stamps: ID3D12Resource,
    /// Cases above 4 GiB run so far, and whether every one was exact through the windows' table
    /// views, and through root views.
    high_cases: u32,
    high_table: bool,
    high_root: bool,
}

impl Bed {
    /// How windows above 4 GiB are reached: the way that was exact in every case above 4 GiB.
    fn high(&self) -> Option<How> {
        match (self.high_cases, self.high_table, self.high_root) {
            (0, ..) => None,
            (_, true, _) => Some(How::Table),
            (_, _, true) => Some(How::Root),
            _ => None,
        }
    }
}

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("scatter");
    let mut bed = match setup(gpu, &mut r) {
        Ok(b) => b,
        Err(e) => {
            r.check("setup", false, e);
            return r;
        }
    };
    let tests: [(&str, fn(&Gpu, &mut Bed, &mut Report) -> R<()>); 6] = [
        ("below_4g", below_4g),
        ("above_4g", above_4g),
        ("above_8g", above_8g),
        ("mixed_dword", mixed_dword),
        ("ring_gpu_upload", ring_gpu_upload),
        ("speed", speed),
    ];
    for (name, f) in tests {
        if let Err(e) = f(gpu, &mut bed, &mut r) {
            r.check(name, false, e);
        }
        if let Some(e) = gpu.removed() {
            r.check(name, false, format!("device removed: {e}"));
            return r;
        }
    }
    r
}

// ---- Setup ----

fn setup(gpu: &Gpu, r: &mut Report) -> R<Bed> {
    let config = std::env::var("VKD3D_CONFIG").unwrap_or_else(|_| "(not set)".into());
    let hvv_off = config.split(',').any(|f| f.trim() == "no_upload_hvv");
    let mut o16 = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
    // SAFETY: plain query.
    let asked = unsafe { gpu.dev.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, (&raw mut o16).cast(), size_of_val(&o16) as u32) };
    r.say(format!(
        "info config: VKD3D_CONFIG={config}; no_upload_hvv {} (upload heaps are in {}); GPUUploadHeapSupported {}",
        if hvv_off { "SET" } else { "not set" },
        if hvv_off { "PC memory, as in game runs" } else { "card memory if the driver offers it" },
        if asked.is_ok() { o16.GPUUploadHeapSupported.as_bool().to_string() } else { "not answered".into() },
    ));
    let card = card::init(&gpu.dev, &gpu.queue, 1 << 30)?;
    let pass = Pass::new(card)?;
    // Before any GPU_UPLOAD buffer exists.
    let up = mapped(gpu, D3D12_HEAP_TYPE_UPLOAD, "UPLOAD", D3D12_RESOURCE_STATE_GENERIC_READ)?;
    let stamps = gpu.readback(256)?;
    let mut regions = Vec::new();
    for (i, (name, target, tiles)) in layout().into_iter().enumerate() {
        regions.push(region(gpu, name, target, tiles, 0x51 + i as u32)?);
    }
    let mut bed = Bed { card, pass, regions, up, gup: None, stamps, high_cases: 0, high_table: true, high_root: true };
    for g in &bed.regions {
        let end = g.mirror + g.model.len() as u64 * 4;
        r.say(format!(
            "info region {}: mirror [{:#x}, {end:#x}), windows {}..={}",
            g.name,
            g.mirror,
            g.mirror / GIB,
            (end - 1) / GIB
        ));
    }
    r.say(format!("info mirror: {:.0} MiB bound", bed.card.bound_bytes() as f64 / (1 << 20) as f64));
    // The harvest's uploads and the readback path, before any store of ours (above 4 GiB too).
    let all: Vec<usize> = (0..bed.regions.len()).collect();
    let ok = audit(gpu, &mut bed, r, "setup", &all, &[], None)?;
    r.check("setup: every region's pattern is in the mirror, read back by copies (below and above 4 GiB)", ok, "9 regions");
    Ok(bed)
}

fn mapped(gpu: &Gpu, heap: D3D12_HEAP_TYPE, kind: &'static str, state: D3D12_RESOURCE_STATES) -> R<Mapped> {
    let res = gpu.committed(heap, RING, D3D12_RESOURCE_FLAG_NONE, state).map_err(|e| format!("{kind} buffer of {} MiB: {e}", RING >> 20))?;
    let mut p = std::ptr::null_mut();
    // SAFETY: a mappable buffer, mapped for the proof's life.
    unsafe { res.Map(0, None, Some(&mut p)) }.map_err(|e| format!("Map of the {kind} buffer: {}", err(e)))?;
    // SAFETY: a buffer.
    let va = unsafe { res.GetGPUVirtualAddress() };
    Ok(Mapped { kind, res, ptr: p as usize, va })
}

/// Write-watched title memory, told to the spine and bound.
pub(super) fn watched(bytes: usize) -> R<usize> {
    // SAFETY: a fresh allocation.
    let p = unsafe {
        VirtualAlloc(None, bytes, MEM_RESERVE | MEM_COMMIT | VIRTUAL_ALLOCATION_TYPE(WRITE_WATCH), PAGE_READWRITE)
    };
    if p.is_null() {
        return Err(format!("VirtualAlloc (write watch) of {bytes:#x} bytes failed"));
    }
    title_memory_allocated(p as usize, bytes);
    if !make_resident(p as u64, bytes as u64) {
        return Err(format!("make_resident refused {bytes:#x} bytes (the mirror's room?)"));
    }
    Ok(p as usize)
}

pub(super) fn offset(at: usize, len: usize) -> R<u64> {
    locate(at as u64, len as u64).map(|m| m.offset).ok_or_else(|| format!("{at:#x}+{len:#x} is not mirrored"))
}

/// One harvest, its card work run and landed (the setup's uploads).
pub(super) fn cycle(gpu: &Gpu) -> R<()> {
    let e = request_harvest();
    let start = Instant::now();
    while !harvested(e) {
        if start.elapsed() > Duration::from_secs(20) {
            return Err("harvest not done in 20 s".into());
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let h = take_harvest(e).ok_or("harvest not handed over")?;
    gpu.execute(&h.work.host);
    gpu.wait(LIMIT)?;
    landed(e);
    drop(h);
    Ok(())
}

/// Moves the directory's cursor to mirror offset `target`: a bound probe tile tells where it is,
/// then regions over reserved address space (no memory, never bound) take the bytes between.
pub(super) fn advance_to(target: u64) -> R<()> {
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
        left -= n as u64;
    }
    Ok(())
}

fn region(gpu: &Gpu, name: &'static str, target: Option<u64>, tiles: usize, tag: u32) -> R<Region> {
    if let Some(t) = target {
        advance_to(t)?;
    }
    let len = tiles * TILE;
    let at = watched(len)?;
    let mirror = offset(at, len)?;
    if let Some(t) = target
        && t != mirror
    {
        return Err(format!("region {name}: placed at mirror {mirror:#x}, wanted {t:#x} (a filler region was refused?)"));
    }
    let model: Vec<u32> = (0..(len / 4) as u32).map(|i| pattern(tag, i)).collect();
    // SAFETY: inside the fresh allocation.
    unsafe { std::ptr::copy_nonoverlapping(model.as_ptr(), at as *mut u32, model.len()) };
    cycle(gpu)?;
    Ok(Region { name, mirror, model })
}

// ---- Reading the mirror and judging it ----

fn read_mirror(gpu: &Gpu, card: &Card, mirror: u64, dwords: usize) -> R<Vec<u32>> {
    const CHUNK: usize = 8 << 20;
    let mut out = Vec::with_capacity(dwords);
    let mut at = 0;
    while at < dwords {
        let n = CHUNK.min(dwords - at);
        out.extend(copy_out(gpu, card.mirror(), mirror + at as u64 * 4, n)?);
        at += n;
    }
    Ok(out)
}

fn snapshot(bed: &Bed, set: &[usize]) -> Vec<Vec<u32>> {
    set.iter().map(|&i| bed.regions[i].model.clone()).collect()
}

/// Compares regions `set` of the mirror with their models, every dword. On a difference it says
/// what kind (`recs`: the records of the stores just made; `before`: the models before them, in
/// `set`'s order), and takes the mirror's contents as the model so that later cases start clean.
fn audit(gpu: &Gpu, bed: &mut Bed, r: &mut Report, label: &str, set: &[usize], recs: &[Rec], before: Option<&[Vec<u32>]>) -> R<bool> {
    let mut ok = true;
    let mut named: Option<HashMap<u64, Rec>> = None;
    for (k, &ri) in set.iter().enumerate() {
        let (mirror, name, n) = (bed.regions[ri].mirror, bed.regions[ri].name, bed.regions[ri].model.len());
        let got = read_mirror(gpu, bed.card, mirror, n)?;
        let model = &bed.regions[ri].model;
        let bad: Vec<usize> = (0..n).filter(|&i| got[i] != model[i]).collect();
        if bad.is_empty() {
            continue;
        }
        ok = false;
        let named = named.get_or_insert_with(|| recs.iter().map(|c| (bed.regions[c.region].mirror + u64::from(c.dword) * 4, *c)).collect());
        let (mut dropped, mut whole, mut other, mut stray) = (0usize, 0usize, 0usize, 0usize);
        let (mut first_named, mut first_stray) = (String::new(), String::new());
        for &i in &bad {
            let m = mirror + i as u64 * 4;
            match named.get(&m) {
                Some(c) => {
                    let old = before.map(|b| b[k][i]);
                    if old == Some(got[i]) {
                        dropped += 1;
                    } else if got[i] == c.data && c.mask != scatter::FULL {
                        whole += 1;
                    } else {
                        other += 1;
                    }
                    if first_named.is_empty() {
                        first_named = format!(
                            "first wrong record: mirror {m:#x} (tile {} dword {} of the region; window {} index {:#x}) mask {:#06b} data {:#010x}: before {} want {:#010x} got {:#010x}",
                            i / TD as usize,
                            i % TD as usize,
                            m / GIB,
                            m % GIB / 4,
                            c.mask,
                            c.data,
                            old.map_or("?".into(), |o| format!("{o:#010x}")),
                            model[i],
                            got[i]
                        );
                    }
                }
                None => {
                    stray += 1;
                    if first_stray.is_empty() {
                        // A store meant for 4, 8 or 12 GiB higher that lost its upper address bits?
                        let wrapped = (1..=3u64).find_map(|w| named.get(&(m + (w << 32))).map(|c| (w, *c)));
                        first_stray = format!(
                            "first dword changed that no record names: mirror {m:#x} (tile {} dword {}): want {:#010x} got {:#010x}{}",
                            i / TD as usize,
                            i % TD as usize,
                            model[i],
                            got[i],
                            match wrapped {
                                Some((w, c)) => format!(
                                    "; a record was meant for mirror {:#x}, {} GiB higher (mask {:#06b} data {:#010x}): the store lost its upper address bits",
                                    m + (w << 32),
                                    4 * w,
                                    c.mask,
                                    c.data
                                ),
                                None => String::new(),
                            }
                        );
                    }
                }
            }
        }
        r.say(format!(
            "info {label}: region {name} at mirror {mirror:#x}: {} of {n} dwords differ: {dropped} records not stored (the old dword is there), {whole} stored whole (mask ignored), {other} records wrong otherwise, {stray} dwords changed that no record names",
            bad.len()
        ));
        for line in [first_named, first_stray] {
            if !line.is_empty() {
                r.say(format!("info {label}: {line}"));
            }
        }
        bed.regions[ri].model = got;
    }
    Ok(ok)
}

// ---- Recording a scatter ----

/// Records ready on the card side: (target, card address of the records, count) per dispatch.
struct Plan {
    dispatches: Vec<(Target, u64, u32)>,
    /// CPU time of the copy into the mapping.
    write_ms: f64,
    bytes: usize,
}

impl Plan {
    fn record(&self, pass: &Pass, l: &ID3D12GraphicsCommandList) {
        for &(target, at, count) in &self.dispatches {
            pass.record_to(l, target, at, count);
        }
    }
}

/// Groups `recs` by the view they go through, writes each group (in index order) into `src` from
/// byte `from`, and makes the spare views `Small` needs.
fn stage(bed: &Bed, how: How, recs: &[Rec], src: &Mapped, from: u64) -> R<Plan> {
    let mut groups: BTreeMap<u64, Vec<Record>> = BTreeMap::new();
    for c in recs {
        let m = bed.regions[c.region].mirror + u64::from(c.dword) * 4;
        let base = match how {
            How::Table | How::Root => m / GIB * GIB,
            How::Small | How::Address => c.part,
        };
        groups.entry(base).or_default().push(Record::new(((m - base) / 4) as u32, c.mask, c.data));
    }
    let mut plan = Plan { dispatches: Vec::new(), write_ms: 0.0, bytes: 0 };
    let mut at = from;
    for (slot, (base, mut v)) in groups.into_iter().enumerate() {
        v.sort_unstable_by_key(|x| x.index());
        if v.windows(2).any(|p| p[0].index() == p[1].index()) {
            return Err("the case made two records for one dword".into());
        }
        let bytes = scatter::as_bytes(&v);
        if at + bytes.len() as u64 > RING {
            return Err(format!("records do not fit the {} buffer", src.kind));
        }
        let start = Instant::now();
        // SAFETY: inside the mapped buffer; nothing on the card reads it now (every list was waited for).
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (src.ptr + at as usize) as *mut u8, bytes.len()) };
        plan.write_ms += start.elapsed().as_secs_f64() * 1000.0;
        plan.bytes += bytes.len();
        let target = match how {
            How::Table => Target::Window(base),
            How::Root => Target::RootWindow(base),
            How::Address => Target::Address(bed.card.address(base)),
            How::Small => {
                let last = v.last().map_or(0, |x| x.index());
                bed.pass.view(slot as u32, base, (u64::from(last) * 4 + 4).next_multiple_of(TILE as u64));
                Target::Spare(slot as u32)
            }
        };
        plan.dispatches.push((target, src.va + at, v.len() as u32));
        at = (at + bytes.len() as u64).next_multiple_of(16);
    }
    Ok(plan)
}

fn apply(bed: &mut Bed, recs: &[Rec]) {
    for c in recs {
        let d = &mut bed.regions[c.region].model[c.dword as usize];
        *d = merge(*d, c.mask, c.data);
    }
}

/// Stores `recs` in one list (barrier, one dispatch a view, barrier) and compares the small regions.
fn store(gpu: &Gpu, bed: &mut Bed, r: &mut Report, label: &str, how: How, recs: &[Rec], card_memory: bool) -> R<bool> {
    let before = snapshot(bed, &SMALL);
    let src = if card_memory { bed.gup.as_ref().ok_or("no GPU_UPLOAD buffer")? } else { &bed.up };
    let plan = stage(bed, how, recs, src, if card_memory { 128 << 20 } else { 0 })?;
    gpu.run(LIMIT, |l| {
        bed.pass.before(l)?;
        plan.record(&bed.pass, l);
        bed.pass.after(l)
    })?;
    apply(bed, recs);
    audit(gpu, bed, r, label, &SMALL, recs, Some(&before))
}

/// The records of a store case over `parts`: every mask at fixed dwords, the first and last dword
/// of each part's first and last tile, and `random` more (at most three quarters of the parts' dwords) at random dwords with random
/// masks: enough that a window's dispatch has more than one row of groups.
fn case_records(bed: &Bed, parts: &[Part], seed: u64, random: usize) -> Vec<Rec> {
    let mut rng = Rng::new(seed);
    let mut used: HashSet<(usize, u32)> = HashSet::new();
    let mut out = Vec::new();
    let add = |out: &mut Vec<Rec>, used: &mut HashSet<(usize, u32)>, p: &Part, dword: u32, mask: u8, data: u32| {
        if used.insert((p.region, dword)) {
            let part = bed.regions[p.region].mirror + (p.first * TILE) as u64;
            out.push(Rec { region: p.region, dword, mask, data, part });
        }
    };
    for p in parts {
        let (a, b) = (p.first as u32 * TD, (p.first + p.tiles) as u32 * TD);
        for mask in 1..=15u8 {
            add(&mut out, &mut used, p, a + 100 + u32::from(mask), mask, rng.next() as u32);
        }
        add(&mut out, &mut used, p, a, 0b0110, rng.next() as u32);
        add(&mut out, &mut used, p, a + TD - 1, 0b1001, rng.next() as u32);
        add(&mut out, &mut used, p, b - TD, 0b0011, rng.next() as u32);
        add(&mut out, &mut used, p, b - 1, 0b1000, rng.next() as u32);
        add(&mut out, &mut used, p, b - 2, scatter::FULL, rng.next() as u32);
    }
    let total: usize = parts.iter().map(|p| p.tiles * TD as usize).sum();
    let want = out.len() + random.min(total * 3 / 4);
    while out.len() < want {
        let p = &parts[rng.below(parts.len() as u64) as usize];
        let dword = p.first as u32 * TD + rng.below(p.tiles as u64 * u64::from(TD)) as u32;
        let mask = 1 + rng.below(15) as u8;
        add(&mut out, &mut used, p, dword, mask, rng.next() as u32);
    }
    out
}

fn windows_of(bed: &Bed, parts: &[Part]) -> String {
    let w: Vec<String> = parts
        .iter()
        .map(|p| {
            let m = bed.regions[p.region].mirror + (p.first * TILE) as u64;
            format!("{} (mirror {m:#x}, {} tiles)", m / GIB, p.tiles)
        })
        .collect();
    format!("windows {}", w.join(", "))
}

// ---- Cases ----

/// Masked stores through windows below 4 GiB: the mirror's start, the last tile of window 0, the
/// first of window 1, the last tile below 4 GiB.
fn below_4g(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    let parts = [
        Part { region: R0, first: 0, tiles: 16 },
        Part { region: R1, first: 0, tiles: 8 },
        Part { region: R1, first: 8, tiles: 8 },
        Part { region: R3, first: 0, tiles: 8 },
    ];
    let recs = case_records(bed, &parts, 0xB10, 200_000);
    let detail = format!("{} records, {}", recs.len(), windows_of(bed, &parts));
    let ok = store(gpu, bed, r, "below_4g table view", How::Table, &recs, false)?;
    r.check("below_4g: masked stores through the windows' table views, every byte of R0 R1 R3 R9 as the model", ok, &detail);
    let recs = case_records(bed, &parts, 0xB11, 200_000);
    let ok = store(gpu, bed, r, "below_4g root view", How::Root, &recs, false)?;
    r.say(format!("info below_4g: the same through root views at the windows' card addresses: {} ({detail})", verdict(ok)));
    Ok(())
}

fn verdict(ok: bool) -> &'static str {
    if ok { "exact" } else { "NOT exact (see the lines above)" }
}

/// The gate: the window at 4 GiB exactly (first tiles of window 4).
fn above_4g(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    high(gpu, bed, r, "above_4g", &[Part { region: R3, first: 8, tiles: 8 }], 0xA40)
}

/// Windows 8 and 9: the last tiles of one, the first of the next.
fn above_8g(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    high(gpu, bed, r, "above_8g", &[Part { region: R9, first: 0, tiles: 8 }, Part { region: R9, first: 8, tiles: 8 }], 0xA80)
}

fn high(gpu: &Gpu, bed: &mut Bed, r: &mut Report, name: &str, parts: &[Part], seed: u64) -> R<()> {
    let mut result = Vec::new();
    for (k, how) in [How::Table, How::Root].into_iter().enumerate() {
        let recs = case_records(bed, parts, seed + k as u64, 200_000);
        let ok = store(gpu, bed, r, &format!("{name} {how:?}"), how, &recs, false)?;
        r.say(format!("info {name}: {} records through {}: {} ({})", recs.len(), way(how), verdict(ok), windows_of(bed, parts)));
        result.push(ok);
    }
    if !result[0] {
        // What exactly fails: views of their own, with the offset in the view or in the address.
        for (k, how) in [How::Small, How::Address].into_iter().enumerate() {
            let recs = case_records(bed, parts, seed + 16 + k as u64, 20_000);
            // (The check below stays failed or passed by the first two ways alone.)
            let ok = store(gpu, bed, r, &format!("{name} {how:?}"), how, &recs, false)?;
            r.say(format!("info {name}: variant, {} records through {}: {}", recs.len(), way(how), verdict(ok)));
        }
    }
    bed.high_cases += 1;
    bed.high_table &= result[0];
    bed.high_root &= result[1];
    r.check(
        &format!("{name}: masked stores above 4 GiB are exact through the window's table view or a root view"),
        result[0] || result[1],
        format!("table view: {}; root view: {}", verdict(result[0]), verdict(result[1])),
    );
    Ok(())
}

fn way(how: How) -> &'static str {
    match how {
        How::Table => "the window's table view (FirstElement = base / 4, 2^28 elements)",
        How::Root => "a root view at the window's card address",
        How::Small => "a table view of its own from the part's first byte (small NumElements)",
        How::Address => "a root view at the card address of the part's first byte",
    }
}

/// A compute shader standing for the title's: it stores bytes 0-1 of `count` dwords of its view
/// (a load, a merge, a store, as a 16-bit store in a translated shader would be).
const WRITER: &str = r#"
#define RS "RootConstants(num32BitConstants=3, b0), DescriptorTable(UAV(u0))"
cbuffer C : register(b0) { uint count; uint first; uint seed; };
RWByteAddressBuffer mem : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint at = (first + id.x) * 4u;
    mem.Store(at, (mem.Load(at) & 0xFFFF0000u) | ((id.x * 0x9E3779B1u + seed) & 0xFFFFu));
}
"#;

fn writer_low(i: u32, seed: u32) -> u32 {
    i.wrapping_mul(0x9E37_79B1).wrapping_add(seed) & 0xFFFF
}

struct Writer {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

impl Writer {
    fn new(gpu: &Gpu) -> R<Writer> {
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        // SAFETY: the source and names live through the call; out pointers are ours.
        let made = unsafe {
            D3DCompile(WRITER.as_ptr().cast(), WRITER.len(), s!("writer"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, Some(&mut errors))
        };
        if let Err(e) = made {
            let text = errors.map(|b| {
                // SAFETY: a blob of text.
                unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned() }
            });
            return Err(format!("compile: {e} {}", text.unwrap_or_default()));
        }
        let code = code.ok_or("no code")?;
        // SAFETY: the blob holds the code.
        let bytes = unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) };
        // SAFETY: the code embeds its root signature.
        let root: ID3D12RootSignature = unsafe { gpu.dev.CreateRootSignature(0, bytes) }.map_err(err)?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: borrowed for the call.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let pso: ID3D12PipelineState = unsafe { gpu.dev.CreateComputePipelineState(&desc) }.map_err(err)?;
        Ok(Writer { root, pso })
    }

    /// The dispatch: `count` dwords from dword `first` of the view at slot `slot` of the bed's heap.
    fn record(&self, gpu: &Gpu, l: &ID3D12GraphicsCommandList, slot: u32, first: u32, count: u32, seed: u32) {
        let constants = [count, first, seed];
        // SAFETY: live objects; the constants are copied at record time.
        unsafe {
            let step = gpu.dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            let mut table = gpu.views.GetGPUDescriptorHandleForHeapStart();
            table.ptr += u64::from(slot * step);
            l.SetDescriptorHeaps(&[Some(gpu.views.clone())]);
            l.SetComputeRootSignature(&self.root);
            l.SetPipelineState(&self.pso);
            l.SetComputeRoot32BitConstants(0, 3, constants.as_ptr().cast(), 0);
            l.SetComputeRootDescriptorTable(1, table);
            l.Dispatch(count.div_ceil(64), 1, 1);
        }
    }
}

/// The card (a shader standing for the title's) stores bytes 0-1 of a dword and our scatter bytes
/// 2-3 of the same dword: both must be there, in both orders, across two lists (sent with no wait
/// between them) and within one list.
fn mixed_dword(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    let writer = Writer::new(gpu)?;
    mixed_at(gpu, bed, r, &writer, "below 4 GiB (R0)", R0, How::Table)?;
    match bed.high() {
        Some(how) => mixed_at(gpu, bed, r, &writer, "above 4 GiB (R3, window 4)", R3, how)?,
        None => r.say("info mixed_dword above 4 GiB: not run, no way to store there passed above_4g and above_8g"),
    }
    Ok(())
}

fn mixed_at(gpu: &Gpu, bed: &mut Bed, r: &mut Report, writer: &Writer, place: &str, region: usize, how: How) -> R<()> {
    const N: u32 = 4096;
    const FIRST: u32 = 512;
    let mirror = bed.regions[region].mirror;
    let mut rng = Rng::new(0x3D + region as u64);
    // The title-style view alone first (a 64 KiB table view at the tile: what translated shaders
    // store through), so that a failure of it is not read as the scatter's.
    {
        let tile = 8usize;
        gpu.raw_uav(0, bed.card.mirror(), mirror + (tile * TILE) as u64, TILE as u64);
        let before = snapshot(bed, &SMALL);
        gpu.run(LIMIT, |l| {
            writer.record(gpu, l, 0, FIRST, N, 0x77);
            Ok(())
        })?;
        let mut named = Vec::new();
        for i in 0..N {
            let dword = tile as u32 * TD + FIRST + i;
            let d = &mut bed.regions[region].model[dword as usize];
            *d = *d & 0xFFFF_0000 | writer_low(i, 0x77);
            named.push(Rec { region, dword, mask: 0b0011, data: writer_low(i, 0x77), part: mirror + (tile * TILE) as u64 });
        }
        let ok = audit(gpu, bed, r, &format!("mixed_dword {place} writer alone"), &SMALL, &named, Some(&before))?;
        r.check(
            &format!("mixed_dword {place}: a title-style shader stores bytes 0-1 through a 64 KiB table view at its tile, exact"),
            ok,
            format!("{N} dwords at mirror {:#x}", mirror + (tile * TILE) as u64 + u64::from(FIRST) * 4),
        );
    }
    let orders = [
        ("two lists, the card's store then ours", true, false),
        ("two lists, ours then the card's store", false, false),
        ("one list, the card's store, our barrier, ours", true, true),
        ("one list, ours, our closing barrier, the card's store", false, true),
    ];
    for (k, (what, card_first, one_list)) in orders.into_iter().enumerate() {
        let tile = 9 + k;
        let seed = 0x1000 * (k as u32 + 1) + 7;
        let part = mirror + (tile * TILE) as u64;
        gpu.raw_uav(1 + k as u32, bed.card.mirror(), part, TILE as u64);
        let recs: Vec<Rec> = (0..N)
            .map(|i| Rec { region, dword: tile as u32 * TD + FIRST + i, mask: 0b1100, data: rng.next() as u32, part })
            .collect();
        let before = snapshot(bed, &SMALL);
        let plan = stage(bed, how, &recs, &bed.up, 0)?;
        let ours = |l: &ID3D12GraphicsCommandList| -> R<()> {
            bed.pass.before(l)?;
            plan.record(&bed.pass, l);
            bed.pass.after(l)
        };
        let cards = |l: &ID3D12GraphicsCommandList| -> R<()> {
            writer.record(gpu, l, 1 + k as u32, FIRST, N, seed);
            Ok(())
        };
        match (one_list, card_first) {
            (true, true) => gpu.run(LIMIT, |l| cards(l).and_then(|()| ours(l)))?,
            (true, false) => gpu.run(LIMIT, |l| ours(l).and_then(|()| cards(l)))?,
            (false, true) => {
                gpu.submit(cards)?;
                gpu.submit(ours)?;
                gpu.wait(LIMIT)?;
            }
            (false, false) => {
                gpu.submit(ours)?;
                gpu.submit(cards)?;
                gpu.wait(LIMIT)?;
            }
        }
        // Either order ends the same: the card's bytes 0-1, our bytes 2-3.
        let mut named = Vec::new();
        for (i, c) in recs.iter().enumerate() {
            let low = writer_low(i as u32, seed);
            bed.regions[region].model[c.dword as usize] = c.data & 0xFFFF_0000 | low;
            named.push(Rec { mask: scatter::FULL, data: c.data & 0xFFFF_0000 | low, ..*c });
        }
        let ok = audit(gpu, bed, r, &format!("mixed_dword {place} {what}"), &SMALL, &named, Some(&before))?;
        r.check(
            &format!("mixed_dword {place}: {what}: bytes 0-1 the card's, bytes 2-3 ours"),
            ok,
            format!("{N} dwords at mirror {:#x}, ours through {}", part + u64::from(FIRST) * 4, way(how)),
        );
    }
    Ok(())
}

/// Timestamps `0..n` of the last list that resolved them into the bed's buffer.
fn stamps(gpu: &Gpu, bed: &Bed, n: usize) -> R<Vec<u64>> {
    let d = gpu.read(&bed.stamps, 0, 2 * n)?;
    Ok((0..n).map(|i| u64::from(d[2 * i]) | u64::from(d[2 * i + 1]) << 32).collect())
}

fn list(v: &[f64]) -> String {
    v.iter().map(|x| format!("{x:.3}")).collect::<Vec<_>>().join(", ")
}

/// The upload ring in card memory: 50 MB in 1,024 copies of 48 KiB into the mirror (one a tile, as
/// whole view tiles go), from an ordinary upload buffer and from a `GPU_UPLOAD` one, card time
/// between two timestamps after the opening barrier; and the CPU's copy into each mapping.
fn ring_gpu_upload(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    const COPIES: usize = 1024;
    const PIECE: usize = 48 * 1024;
    const REPS: usize = 3;
    match mapped(gpu, D3D12_HEAP_TYPE_GPU_UPLOAD, "GPU_UPLOAD", D3D12_RESOURCE_STATE_COMMON) {
        Ok(m) => {
            r.check("ring_gpu_upload: a GPU_UPLOAD buffer of the ring's size is made and mapped", true, format!("{} MiB", RING >> 20));
            bed.gup = Some(m);
        }
        Err(e) => r.check("ring_gpu_upload: a GPU_UPLOAD buffer of the ring's size is made and mapped", false, e),
    }
    let mb = (COPIES * PIECE) as f64 / 1e6;
    let dest = bed.regions[S2].mirror;
    let mut payload = vec![0u32; COPIES * PIECE / 4];
    for card_memory in [false, true] {
        if card_memory && bed.gup.is_none() {
            continue;
        }
        let kind = if card_memory { "GPU_UPLOAD" } else { "UPLOAD" };
        let (mut card_ms, mut closed_ms, mut cpu_ms) = (Vec::new(), Vec::new(), Vec::new());
        for rep in 0..REPS {
            let tag = 0x90 + rep as u32 + if card_memory { 8 } else { 0 };
            payload.iter_mut().enumerate().for_each(|(i, d)| *d = pattern(tag, i as u32));
            let src = if card_memory { bed.gup.as_ref().ok_or("no GPU_UPLOAD buffer")? } else { &bed.up };
            let start = Instant::now();
            // SAFETY: 50 MB inside the 256 MiB mapping; no list is on the card.
            unsafe { std::ptr::copy_nonoverlapping(payload.as_ptr(), src.ptr as *mut u32, payload.len()) };
            cpu_ms.push(start.elapsed().as_secs_f64() * 1000.0);
            gpu.run(LIMIT, |l| {
                bed.pass.before_plain_copies(l)?;
                gpu.timestamp(l, 0);
                for k in 0..COPIES {
                    // SAFETY: live buffers, ranges inside both.
                    unsafe { l.CopyBufferRegion(bed.card.mirror(), dest + (k * TILE) as u64, &src.res, (k * PIECE) as u64, PIECE as u64) };
                }
                gpu.timestamp(l, 1);
                bed.pass.after_plain_copies(l)?;
                gpu.timestamp(l, 2);
                gpu.resolve_timestamps(l, 3, &bed.stamps);
                Ok(())
            })?;
            let t = stamps(gpu, bed, 3)?;
            card_ms.push(gpu.ms(t[1].saturating_sub(t[0])));
            closed_ms.push(gpu.ms(t[2].saturating_sub(t[0])));
            for k in 0..COPIES {
                bed.regions[S2].model[k * TD as usize..k * TD as usize + PIECE / 4].copy_from_slice(&payload[k * PIECE / 4..(k + 1) * PIECE / 4]);
            }
        }
        let ok = audit(gpu, bed, r, &format!("ring_gpu_upload copies from {kind}"), &[S2], &[], None)?;
        r.check(&format!("ring_gpu_upload: {mb:.1} MB in {COPIES} copies of 48 KiB from {kind}: the mirror holds them exactly"), ok, "region S2");
        let (card_list, closed_list, cpu_list) = (list(&card_ms), list(&closed_ms), list(&cpu_ms));
        let (m, c) = (median(&mut card_ms), median(&mut cpu_ms));
        r.say(format!(
            "info ring_gpu_upload: from {kind}: card ms [{card_list}] (median {m:.3} ms = {:.2} GB/s, {:.2} us a copy; to after the closing barrier [{closed_list}]); CPU copy into the mapping ms [{cpu_list}] (median {:.4} ms per MB = {:.2} GB/s)",
            mb / 1000.0 / (m / 1000.0).max(1e-9),
            m * 1000.0 / COPIES as f64,
            c / mb,
            mb / 1000.0 / (c / 1000.0).max(1e-9),
        ));
    }
    // The card-memory buffer as the scatter's record source.
    if bed.gup.is_some() {
        let parts = [Part { region: R0, first: 0, tiles: 16 }, Part { region: R1, first: 0, tiles: 8 }, Part { region: R1, first: 8, tiles: 8 }];
        let recs = case_records(bed, &parts, 0x6A, 200_000);
        let ok = store(gpu, bed, r, "ring_gpu_upload records from GPU_UPLOAD", How::Table, &recs, true)?;
        r.check(
            "ring_gpu_upload: the scatter reads its records from the GPU_UPLOAD buffer (a root view at its card address), exact",
            ok,
            format!("{} records, {}", recs.len(), windows_of(bed, &parts)),
        );
    }
    Ok(())
}

/// `records` records over `tiles` tiles shared out over `regions` (tiles from each region's start,
/// about `records / tiles` distinct dwords a tile; half the masks whole dwords).
fn speed_records(bed: &Bed, regions: &[usize], records: usize, tiles: usize, rng: &mut Rng) -> Vec<Rec> {
    let per_region = tiles / regions.len();
    let per_tile = records / tiles;
    let mut out = Vec::with_capacity(records);
    for &region in regions {
        let part = bed.regions[region].mirror;
        for tile in 0..per_region as u32 {
            // An odd step visits every dword of the tile once.
            let (start, step) = (rng.below(u64::from(TD)) as u32, (rng.below(u64::from(TD / 2)) as u32) * 2 + 1);
            for j in 0..per_tile as u32 {
                let dword = tile * TD + (start + j * step) % TD;
                let bits = rng.next();
                let mask = if bits & 1 == 0 { scatter::FULL } else { 1 + ((bits >> 1) % 14) as u8 };
                out.push(Rec { region, dword, mask, data: (bits >> 16) as u32, part });
            }
        }
    }
    out
}

/// Card time of the pass by size: one list of one dispatch a window, two timestamps after the
/// opening barrier. No threshold but exact contents.
fn speed(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    const REPS: usize = 3;
    let ok = audit(gpu, bed, r, "speed, before", &SPEED, &[], None)?;
    r.check("speed: the speed regions are as the earlier cases left them (nothing strayed into them)", ok, "S2 S5 S6 S7 S10");
    let shapes: [(usize, usize, &[usize]); 3] =
        [(60_000, 200, &[S2]), (600_000, 2000, &[S2, S5]), (1_600_000, 6000, &[S2, S5, S6, S7, S10])];
    let mut rng = Rng::new(0x5EED);
    for (records, tiles, regions) in shapes {
        let how = if regions.len() == 1 {
            How::Table
        } else {
            match bed.high() {
                Some(h) => h,
                None => {
                    r.say(format!("info speed: {records} records in {} windows: not run, no way to store above 4 GiB passed", regions.len()));
                    continue;
                }
            }
        };
        for card_memory in [false, true] {
            if card_memory && bed.gup.is_none() {
                r.say("info speed: records from GPU_UPLOAD: not run, no such buffer");
                continue;
            }
            let kind = if card_memory { "GPU_UPLOAD" } else { "UPLOAD" };
            let (mut card_ms, mut closed_ms, mut write_ms) = (Vec::new(), Vec::new(), Vec::new());
            let (mut count, mut bytes) = (0, 0);
            for _ in 0..REPS {
                let recs = speed_records(bed, regions, records, tiles, &mut rng);
                let src = if card_memory { bed.gup.as_ref().ok_or("no GPU_UPLOAD buffer")? } else { &bed.up };
                let plan = stage(bed, how, &recs, src, 0)?;
                gpu.run(LIMIT, |l| {
                    bed.pass.before(l)?;
                    gpu.timestamp(l, 0);
                    plan.record(&bed.pass, l);
                    gpu.timestamp(l, 1);
                    bed.pass.after(l)?;
                    gpu.timestamp(l, 2);
                    gpu.resolve_timestamps(l, 3, &bed.stamps);
                    Ok(())
                })?;
                let t = stamps(gpu, bed, 3)?;
                card_ms.push(gpu.ms(t[1].saturating_sub(t[0])));
                closed_ms.push(gpu.ms(t[2].saturating_sub(t[0])));
                write_ms.push(plan.write_ms);
                (count, bytes) = (recs.len(), plan.bytes);
                apply(bed, &recs);
            }
            let what = format!(
                "{count} records ({:.1} MB) over {tiles} tiles in {} window(s), records from {kind}, through {}",
                bytes as f64 / 1e6,
                regions.len(),
                if how == How::Table { "table views" } else { "root views" }
            );
            let ok = audit(gpu, bed, r, &format!("speed {what}"), regions, &[], None)?;
            r.check(&format!("speed: {what}: every dword of the regions as the model after {REPS} passes"), ok, "");
            let (card_list, closed_list, write_list) = (list(&card_ms), list(&closed_ms), list(&write_ms));
            let m = median(&mut card_ms);
            r.say(format!(
                "info speed: {what}: card ms [{card_list}] (median {m:.3} ms = {:.3} ms a dispatch, {:.1} M records/s; to after the closing barrier [{closed_list}]); CPU copy of the records into the mapping ms [{write_list}]",
                m / regions.len() as f64,
                count as f64 / 1e6 / (m / 1000.0).max(1e-9),
            ));
        }
    }
    Ok(())
}
