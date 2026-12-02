//! The card-side compare (`victory-gpu2::memory::compare`, session 2.8b step 7) on the real host
//! stack, driven directly: the real mirror with synthetic regions in windows 0, 1, 2, 4, 51, 56 and
//! 58, a reference `R` filled from it, "card" writes made by plain copies of the proof's own, and
//! the compare pass's lists. Synthetic memory only, no title data.
//!
//! Every compare is judged against a CPU model (the mirror's bytes and `R`'s bytes, block by
//! block): the blocks it must report are those of its entries where the two differ; each must come
//! back once with the mirror's bytes, no other block may, and `R` then holds the mirror's bytes
//! there. Cases: `exact`, `scatter_records` (title-style records go into the mirror and `R`; a
//! mixed dword is reported), `no_slot` (a tile with no slot, a slot not ready), `edges`,
//! `overflow`, `rate` (card time by size and share of blocks changed; the 700 MB / 1 % case
//! against 2.2 ms) and a last audit of every byte of the mirror and of `R`. Lines `ok`/`FAIL` are
//! checks; lines `info` are measurements.

use std::collections::HashSet;

use victory_gpu2::memory::card::{self, Card};
use victory_gpu2::memory::compare::{self, Piece, Set, TileRef};
use victory_gpu2::memory::scatter::{self, Record};
use windows::Win32::Graphics::Direct3D12::*;

use super::scatter::{advance_to, cycle, offset, watched};
use super::{LIMIT, Options, Rng, copy_out, median, pattern};
use crate::Report;
use crate::gpu::{Gpu, R, err};

const TILE: usize = 64 * 1024;
const BLOCK: usize = 256;
const GIB: u64 = 1 << 30;
/// Tiles of a large region (seven of them: 10,703 tiles, 701 MB) and of an edge region (8 on each
/// side of a window boundary).
const BIG_TILES: usize = 1529;
const EDGE_TILES: usize = 16;
/// The most found blocks the proof's pass takes (10 % of 700 MB is 273,920 blocks).
const PROOF_CAP: u32 = 300_000;
/// The proof's upload buffer: entries from byte 0, card-write payloads from 1 MiB, scatter records
/// and table entries from 32 MiB.
const UP_BYTES: u64 = 64 << 20;
const PAYLOAD_AT: u64 = 1 << 20;
const RECORDS_AT: u64 = 32 << 20;
/// The line the 700 MB / 1 % case is held to (ms of card time).
const BAR_MS: f64 = 2.2;

const B0: usize = 0;
const E1: usize = 1;
const B2: usize = 3;
const E51: usize = 5;
const BIG: [usize; 7] = [0, 2, 3, 4, 6, 7, 8];
const EDGE: [usize; 2] = [E1, E51];
/// The tile of each edge region that has no slot.
const NO_SLOT_TILE: usize = 15;

/// (name, mirror offset wanted (None: the mirror's start), tiles).
fn layout() -> [(&'static str, Option<u64>, usize); 9] {
    let t = TILE as u64;
    [
        ("B0 (window 0)", None, BIG_TILES),
        ("E1 (across 1 GiB: windows 0 and 1)", Some(GIB - 8 * t), EDGE_TILES),
        ("B1 (window 1)", Some(GIB + 64 * t), BIG_TILES),
        ("B2 (window 2)", Some(2 * GIB), BIG_TILES),
        ("B4 (window 4)", Some(4 * GIB), BIG_TILES),
        ("E51 (across 51 GiB: windows 50 and 51)", Some(51 * GIB - 8 * t), EDGE_TILES),
        ("B51 (window 51)", Some(51 * GIB + 64 * t), BIG_TILES),
        ("B56 (window 56)", Some(56 * GIB), BIG_TILES),
        ("B58 (window 58)", Some(58 * GIB), BIG_TILES),
    ]
}

struct Region {
    name: &'static str,
    mirror: u64,
    tiles: usize,
    /// Tile `k` has slot `slot0 + k` of `R` (unless it is in `bare`).
    slot0: u32,
    /// Tiles whose table entry says "no slot".
    bare: Vec<usize>,
    /// What the mirror must hold, and what `R` must hold (by tile, as the mirror).
    m: Vec<u8>,
    t: Vec<u8>,
}

struct Mapped {
    kind: &'static str,
    res: ID3D12Resource,
    ptr: usize,
    va: u64,
}

impl Mapped {
    fn put(&self, at: u64, bytes: &[u8]) -> R<()> {
        if at + bytes.len() as u64 > UP_BYTES {
            return Err(format!("{} bytes at {at:#x} do not fit the proof's upload buffer", bytes.len()));
        }
        // SAFETY: inside the mapping; no list is on the card (every one was waited for).
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (self.ptr + at as usize) as *mut u8, bytes.len()) };
        Ok(())
    }
}

struct Bed {
    card: &'static Card,
    scatter: scatter::Pass,
    pass: compare::Pass,
    regions: Vec<Region>,
    up: Mapped,
    staging: ID3D12Resource,
    stamps: ID3D12Resource,
}

impl Bed {
    /// The region and the byte in it of mirror offset `mirror`.
    fn place(&self, mirror: u64) -> Option<(usize, usize)> {
        self.regions.iter().position(|g| mirror >= g.mirror && mirror < g.mirror + (g.tiles * TILE) as u64).map(|i| (i, (mirror - self.regions[i].mirror) as usize))
    }

    /// The whole tiles `tiles` of region `region` that have a slot, as pieces. A piece's "title
    /// address" is its tile's mirror offset (what the decoder gives back for a found block).
    fn whole(&self, region: usize, tiles: std::ops::Range<usize>) -> Vec<Piece> {
        tiles.filter(|k| !self.regions[region].bare.contains(k)).map(|k| self.piece(region, k, 0, TILE)).collect()
    }

    fn piece(&self, region: usize, tile: usize, from: usize, to: usize) -> Piece {
        let g = &self.regions[region];
        let mirror = g.mirror + (tile * TILE) as u64;
        Piece { tile: mirror, mirror, slot: g.slot0 + tile as u32, from: from as u32, to: to as u32 }
    }
}

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("compare");
    let mut bed = match setup(gpu, &mut r) {
        Ok(b) => b,
        Err(e) => {
            r.check("setup", false, e);
            return r;
        }
    };
    let tests: [(&str, fn(&Gpu, &mut Bed, &mut Report) -> R<()>); 8] = [
        ("exact", exact),
        ("scatter_records", scatter_records),
        ("no_slot", no_slot),
        ("edges", edges),
        ("overflow", overflow),
        ("rate", rate),
        ("variants", variants),
        ("last audit", last_audit),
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
    r.say(format!(
        "info config: VKD3D_CONFIG={}; VICTORY_COMPARE={} (this proof drives a pass of its own either way)",
        std::env::var("VKD3D_CONFIG").unwrap_or_else(|_| "(not set)".into()),
        std::env::var("VICTORY_COMPARE").unwrap_or_else(|_| "(not set)".into()),
    ));
    let card = card::init(&gpu.dev, &gpu.queue, 1 << 30)?;
    let scatter = scatter::Pass::new(card)?;
    let up = mapped(gpu)?;
    let mut regions = Vec::new();
    let mut slot0 = 0u32;
    for (i, (name, target, tiles)) in layout().into_iter().enumerate() {
        if let Some(t) = target {
            advance_to(t)?;
        }
        let len = tiles * TILE;
        let at = watched(len)?;
        let mirror = offset(at, len)?;
        if target.is_some_and(|t| t != mirror) {
            return Err(format!("region {name}: placed at mirror {mirror:#x}, wanted {:#x}", target.unwrap_or(0)));
        }
        let mut m = vec![0u8; len];
        for (k, d) in m.chunks_exact_mut(4).enumerate() {
            d.copy_from_slice(&pattern(0x61 + i as u32, k as u32).to_le_bytes());
        }
        // SAFETY: inside the fresh allocation.
        unsafe { std::ptr::copy_nonoverlapping(m.as_ptr(), at as *mut u8, len) };
        cycle(gpu)?;
        let bare = if tiles == EDGE_TILES { vec![NO_SLOT_TILE] } else { Vec::new() };
        regions.push(Region { name, mirror, tiles, slot0, bare, t: m.clone(), m });
        slot0 += tiles as u32;
    }
    let pass = compare::Pass::new(card, &scatter, u64::from(slot0) * TILE as u64, PROOF_CAP, false)?;
    r.check(
        "setup: the compare pass is made (R, slot tables, out buffer, both shaders compiled)",
        pass.slots() >= slot0 && scatter.stores_reference(),
        format!(
            "R {} MiB = {} slots ({slot0} used), out buffer for {} blocks ({:.1} MB), entries and records from a {} buffer",
            u64::from(pass.slots()) * TILE as u64 >> 20,
            pass.slots(),
            pass.cap_max(),
            compare::out_bytes(pass.cap_max()) as f64 / 1e6,
            up.kind
        ),
    );
    let staging = gpu.readback(compare::out_bytes(PROOF_CAP))?;
    let stamps = gpu.readback(256)?;
    let mut bed = Bed { card, scatter, pass, regions, up, staging, stamps };
    for g in &bed.regions {
        let end = g.mirror + (g.tiles * TILE) as u64;
        r.say(format!(
            "info region {}: mirror [{:#x}, {end:#x}), windows {}..={}, slots {}..{}",
            g.name,
            g.mirror,
            g.mirror / GIB,
            (end - 1) / GIB,
            g.slot0,
            g.slot0 + g.tiles as u32
        ));
    }
    r.say(format!("info mirror: {:.0} MiB bound", bed.card.bound_bytes() as f64 / (1 << 20) as f64));
    // The slot tables (as a harvest's sync list writes them: copies from an upload buffer) and
    // R filled from the mirror, slot by slot.
    let mut at = RECORDS_AT;
    let mut tables = Vec::new();
    for g in &bed.regions {
        let entries: Vec<u8> = (0..g.tiles)
            .flat_map(|k| if g.bare.contains(&k) { compare::NO_SLOT } else { g.slot0 + k as u32 }.to_le_bytes())
            .collect();
        bed.up.put(at, &entries)?;
        tables.push((compare::Pass::table_at(g.mirror), at, entries.len() as u64));
        at += (entries.len() as u64).next_multiple_of(16);
    }
    gpu.run(LIMIT, |l| {
        bed.scatter.before_plain_copies(l)?;
        for &(to, from, len) in &tables {
            // SAFETY: live buffers, ranges inside both.
            unsafe { l.CopyBufferRegion(bed.pass.tables(), to, &bed.up.res, from, len) };
        }
        for g in &bed.regions {
            // SAFETY: as above.
            unsafe { l.CopyBufferRegion(bed.pass.reference(), u64::from(g.slot0) * TILE as u64, bed.card.mirror(), g.mirror, (g.tiles * TILE) as u64) };
        }
        bed.scatter.after_plain_copies(l)
    })?;
    // The tables as written, and the edge regions' mirror and R.
    let mut ok = true;
    let mut detail = String::new();
    for g in &bed.regions {
        let got = copy_out(gpu, bed.pass.tables(), compare::Pass::table_at(g.mirror), g.tiles)?;
        for (k, &slot) in got.iter().enumerate() {
            let want = if g.bare.contains(&k) { compare::NO_SLOT } else { g.slot0 + k as u32 };
            if slot != want && ok {
                ok = false;
                detail = format!("region {} tile {k}: table entry {slot:#x}, want {want:#x}", g.name);
            }
        }
    }
    // An entry no region owns still says "no slot" (the pass's first list).
    let free = copy_out(gpu, bed.pass.tables(), compare::Pass::table_at(3 * GIB), 16)?;
    if free.iter().any(|&s| s != compare::NO_SLOT) {
        ok = false;
        detail = format!("window 3's table (no region there) holds {:#x}, want 0xffffffff", free[0]);
    }
    r.check("setup: the slot tables hold each tile's slot, and \"no slot\" everywhere else", ok, detail);
    let ok = audit(gpu, &mut bed, r, "setup", &[B0, E1, E51], true)?;
    r.check("setup: the mirror holds the patterns and R holds the mirror's bytes (B0 and the edge regions, every byte)", ok, "");
    Ok(bed)
}

/// The proof's upload buffer, in card memory if the driver gives one (as the core's ring).
fn mapped(gpu: &Gpu) -> R<Mapped> {
    let (kind, res) = match gpu.committed(D3D12_HEAP_TYPE_GPU_UPLOAD, UP_BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON) {
        Ok(res) => ("GPU_UPLOAD", res),
        Err(_) => ("UPLOAD", gpu.committed(D3D12_HEAP_TYPE_UPLOAD, UP_BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ)?),
    };
    let mut p = std::ptr::null_mut();
    // SAFETY: a mappable buffer, mapped for the proof's life.
    unsafe { res.Map(0, None, Some(&mut p)) }.map_err(|e| format!("Map of the {kind} buffer: {}", err(e)))?;
    // SAFETY: a buffer.
    let va = unsafe { res.GetGPUVirtualAddress() };
    Ok(Mapped { kind, res, ptr: p as usize, va })
}

// ---- Reading the card and judging it ----

fn read_bytes(gpu: &Gpu, res: &ID3D12Resource, at: u64, len: usize) -> R<Vec<u8>> {
    const CHUNK: usize = 16 << 20;
    let mut out = Vec::with_capacity(len);
    let mut done = 0;
    while done < len {
        let n = CHUNK.min(len - done);
        for d in copy_out(gpu, res, at + done as u64, n / 4)? {
            out.extend_from_slice(&d.to_le_bytes());
        }
        done += n;
    }
    Ok(out)
}

/// The first byte where `got` and `want` differ, said as tile / block / byte with the dwords.
fn first_wrong(got: &[u8], want: &[u8]) -> Option<String> {
    let i = (0..want.len()).find(|&i| got[i] != want[i])?;
    let wrong = (0..want.len() / BLOCK).filter(|&b| got[b * BLOCK..(b + 1) * BLOCK] != want[b * BLOCK..(b + 1) * BLOCK]).count();
    let d = i / 4 * 4;
    let dword = |v: &[u8]| u32::from_le_bytes([v[d], v[d + 1], v[d + 2], v[d + 3]]);
    Some(format!(
        "{wrong} blocks wrong; first at tile {} block {} byte {} of the block: want dword {:#010x} got {:#010x}",
        i / TILE,
        i % TILE / BLOCK,
        i % BLOCK,
        dword(want),
        dword(got)
    ))
}

/// Compares regions `set` of the mirror with their models, every byte, and (`twin`) their slots of
/// `R` with theirs. A difference is said, and the card's contents become the model so that later
/// cases start from what is there.
fn audit(gpu: &Gpu, bed: &mut Bed, r: &mut Report, label: &str, set: &[usize], twin: bool) -> R<bool> {
    let mut ok = true;
    for &i in set {
        let (mirror, len, name, slot0) = (bed.regions[i].mirror, bed.regions[i].tiles * TILE, bed.regions[i].name, bed.regions[i].slot0);
        let got = read_bytes(gpu, bed.card.mirror(), mirror, len)?;
        if let Some(what) = first_wrong(&got, &bed.regions[i].m) {
            ok = false;
            r.say(format!("info {label}: the MIRROR of region {name} (mirror {mirror:#x}) is not as the model: {what}"));
            bed.regions[i].m = got;
        }
        if !twin {
            continue;
        }
        // (A tile whose table entry says "no slot" keeps in "its" slot what setup copied
        // there: nothing may store into it.)
        let got = read_bytes(gpu, bed.pass.reference(), u64::from(slot0) * TILE as u64, len)?;
        if let Some(what) = first_wrong(&got, &bed.regions[i].t) {
            ok = false;
            r.say(format!("info {label}: R of region {name} (slots from {slot0}) is not as the model: {what}"));
            bed.regions[i].t = got;
        }
    }
    Ok(ok)
}

// ---- The card's writes, ours, and the compare ----

/// One store into the mirror: bytes at byte `at` of a region.
struct Write {
    region: usize,
    at: usize,
    bytes: Vec<u8>,
}

/// "Card" writes: plain copies of the proof's own into the mirror (nothing goes to `R`), in one
/// list; the mirror's model follows.
fn card_writes(gpu: &Gpu, bed: &mut Bed, writes: &[Write]) -> R<()> {
    let mut payload = Vec::new();
    let mut copies = Vec::with_capacity(writes.len());
    for w in writes {
        copies.push((bed.regions[w.region].mirror + w.at as u64, PAYLOAD_AT + payload.len() as u64, w.bytes.len() as u64));
        payload.extend_from_slice(&w.bytes);
        payload.resize(payload.len().next_multiple_of(4), 0);
    }
    if PAYLOAD_AT + payload.len() as u64 > RECORDS_AT {
        return Err("the card writes' payload does not fit".into());
    }
    bed.up.put(PAYLOAD_AT, &payload)?;
    gpu.run(LIMIT, |l| {
        bed.scatter.before_plain_copies(l)?;
        for &(to, from, len) in &copies {
            // SAFETY: live buffers, ranges inside both.
            unsafe { l.CopyBufferRegion(bed.card.mirror(), to, &bed.up.res, from, len) };
        }
        bed.scatter.after_plain_copies(l)
    })?;
    for w in writes {
        bed.regions[w.region].m[w.at..w.at + w.bytes.len()].copy_from_slice(&w.bytes);
    }
    Ok(())
}

/// A title-style scatter record: dword `dword` of a region, bytes `mask` from `data`.
#[derive(Clone, Copy)]
struct Rec {
    region: usize,
    dword: usize,
    mask: u8,
    data: u32,
}

/// The records as the pass's dispatches (one a window), staged in the upload buffer.
fn stage_records(bed: &Bed, recs: &[Rec]) -> R<Vec<(u64, u64, u32)>> {
    let mut by_window: std::collections::BTreeMap<u64, Vec<Record>> = Default::default();
    for c in recs {
        let m = bed.regions[c.region].mirror + (c.dword * 4) as u64;
        by_window.entry(m / GIB * GIB).or_default().push(Record::new((m % GIB / 4) as u32, c.mask, c.data));
    }
    let mut at = RECORDS_AT;
    let mut out = Vec::new();
    for (window, mut v) in by_window {
        v.sort_unstable_by_key(|x| x.index());
        if v.windows(2).any(|p| p[0].index() == p[1].index()) {
            return Err("the case made two records for one dword".into());
        }
        bed.up.put(at, scatter::as_bytes(&v))?;
        out.push((window, bed.up.va + at, v.len() as u32));
        at += (v.len() as u64 * 8).next_multiple_of(16);
    }
    Ok(out)
}

fn record_scatter(bed: &Bed, l: &ID3D12GraphicsCommandList, staged: &[(u64, u64, u32)]) -> R<()> {
    bed.scatter.before(l)?;
    for &(window, at, count) in staged {
        bed.scatter.record(l, window, at, count);
    }
    bed.scatter.after(l)
}

/// What the scatter shader must do with `recs`: the mirror's dword and (where the tile has a slot)
/// `R`'s dword each take the record's bytes by its mask.
fn apply_records(bed: &mut Bed, recs: &[Rec]) {
    for c in recs {
        let g = &mut bed.regions[c.region];
        let at = c.dword * 4;
        let merged = |v: &[u8]| scatter::merge(u32::from_le_bytes([v[at], v[at + 1], v[at + 2], v[at + 3]]), c.mask, c.data).to_le_bytes();
        let m = merged(&g.m);
        g.m[at..at + 4].copy_from_slice(&m);
        if !g.bare.contains(&(at / TILE)) {
            let t = merged(&g.t);
            g.t[at..at + 4].copy_from_slice(&t);
        }
    }
}

/// One compare's results.
struct Outcome {
    /// Blocks the card says differ; of them, those in the buffer.
    count: u32,
    taken: u32,
    /// Card ms: the dispatches; to the end of the barrier behind them; to the end of the list
    /// (with the copy to staging).
    ms: [f64; 3],
    /// Whether it was exact (see [`compare_and_judge`]).
    ok: bool,
}

/// Runs the compare of `pieces` with cap `cap` and judges it against the models: the blocks of its
/// entries where the mirror's model and `R`'s differ must be reported (all of them when they fit
/// the cap, else exactly `cap` of them), each once, with the mirror's bytes; no other block. `R`'s
/// model takes the reported blocks. A failure is said in full (`label`: the case).
fn compare_and_judge(gpu: &Gpu, bed: &mut Bed, r: &mut Report, label: &str, pieces: &[Piece], cap: u32) -> R<Outcome> {
    let set = Set::new(pieces, Vec::new(), |blocks| cap.min(blocks as u32));
    if set.is_empty() {
        return Err(format!("{label}: a compare of nothing"));
    }
    bed.up.put(0, compare::as_bytes(&set.entries))?;
    gpu.run(LIMIT, |l| {
        bed.pass.before(l)?;
        gpu.timestamp(l, 0);
        bed.pass.record(l, &bed.scatter, bed.up.va, &set)?;
        gpu.timestamp(l, 1);
        bed.pass.after_compares(l)?;
        gpu.timestamp(l, 2);
        bed.pass.copy_out(l, &bed.staging, 0, set.cap);
        bed.pass.after(l)?;
        gpu.timestamp(l, 3);
        gpu.resolve_timestamps(l, 4, &bed.stamps);
        Ok(())
    })?;
    let d = gpu.read(&bed.stamps, 0, 8)?;
    let t: Vec<u64> = (0..4).map(|i| u64::from(d[2 * i]) | u64::from(d[2 * i + 1]) << 32).collect();
    let ms = [gpu.ms(t[1].saturating_sub(t[0])), gpu.ms(t[2].saturating_sub(t[0])), gpu.ms(t[3].saturating_sub(t[0]))];
    let bytes = compare::out_bytes(set.cap) as usize;
    let words = gpu.read(&bed.staging, 0, bytes / 4)?;
    // SAFETY: `words` is `bytes` initialised bytes; any bytes are valid `u8`s.
    let out = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), bytes) };
    // What must be found: mirror offset of the block → nothing yet.
    let mut expected: HashSet<u64> = HashSet::new();
    for (e, &tile) in set.entries.iter().zip(&set.tiles) {
        let (region, at) = bed.place(tile).ok_or("an entry outside every region")?;
        let g = &bed.regions[region];
        for b in e.blocks() {
            let x = at + b as usize * BLOCK;
            if g.m[x..x + BLOCK] != g.t[x..x + BLOCK] {
                expected.insert(tile + u64::from(b) * BLOCK as u64);
            }
        }
    }
    let mut got: Vec<(u64, &[u8])> = Vec::new();
    let decoded = compare::decode(&set, out, |a, b| got.push((a, b)))?;
    let want_taken = (expected.len() as u32).min(set.cap);
    let mut seen: HashSet<u64> = HashSet::new();
    let (mut twice, mut unexpected, mut wrong_bytes) = (0u32, 0u32, 0u32);
    let mut first = String::new();
    let mut say_first = |s: String| {
        if first.is_empty() {
            first = s;
        }
    };
    let name = |bed: &Bed, a: u64| match bed.place(a) {
        Some((i, at)) => format!("mirror {a:#x} (window {}, region {} tile {} block {})", a / GIB, bed.regions[i].name, at / TILE, at % TILE / BLOCK),
        None => format!("mirror {a:#x} (in no region)"),
    };
    for &(a, block) in &got {
        if !seen.insert(a) {
            twice += 1;
            say_first(format!("reported twice: {}", name(bed, a)));
            continue;
        }
        let Some((i, at)) = bed.place(a) else {
            unexpected += 1;
            continue;
        };
        if !expected.contains(&a) {
            unexpected += 1;
            say_first(format!("reported though the mirror and R are equal there by the model: {}", name(bed, a)));
        }
        let want = &bed.regions[i].m[at..at + BLOCK];
        if block != want {
            wrong_bytes += 1;
            let k = (0..BLOCK).find(|&k| block[k] != want[k]).unwrap_or(0) / 4 * 4;
            let dw = |v: &[u8]| u32::from_le_bytes([v[k], v[k + 1], v[k + 2], v[k + 3]]);
            say_first(format!("wrong bytes for {}: dword {} of the block: expected {:#010x} got {:#010x}", name(bed, a), k / 4, dw(want), dw(block)));
        }
        // R holds what the card stored there: the mirror's bytes.
        let g = &mut bed.regions[i];
        g.t[at..at + BLOCK].copy_from_slice(&g.m[at..at + BLOCK]);
    }
    let missing: Vec<u64> = if expected.len() as u32 <= set.cap { expected.iter().copied().filter(|a| !seen.contains(a)).collect() } else { Vec::new() };
    if let Some(&a) = missing.iter().min() {
        say_first(format!("changed and not reported: {}", name(bed, a)));
    }
    let ok = decoded.count as usize == expected.len()
        && decoded.taken == want_taken
        && decoded.bad == 0
        && twice == 0
        && unexpected == 0
        && wrong_bytes == 0
        && missing.is_empty();
    if !ok {
        r.say(format!(
            "info {label}: NOT exact: {} entries in {} windows, {} blocks compared, cap {}: the card counted {} (model {}), {} records read (want {want_taken}), {} bad ids, {twice} twice, {unexpected} unexpected, {wrong_bytes} with wrong bytes, {} missing",
            set.entries.len(),
            set.dispatches.len(),
            set.blocks,
            set.cap,
            decoded.count,
            expected.len(),
            decoded.taken,
            decoded.bad,
            missing.len()
        ));
        if !first.is_empty() {
            r.say(format!("info {label}: first wrong block: {first}"));
        }
    }
    Ok(Outcome { count: decoded.count, taken: decoded.taken, ms, ok })
}

/// `count` distinct blocks of `tiles` tiles from the start of each of `regions`, each with a card
/// write of 1 to 16 bytes inside it that changes every byte it stores.
fn random_writes(bed: &Bed, regions: &[usize], tiles: usize, count: usize, rng: &mut Rng) -> Vec<Write> {
    let per = tiles * (TILE / BLOCK);
    let total = regions.len() * per;
    let mut picked: HashSet<usize> = HashSet::with_capacity(count);
    let mut out = Vec::with_capacity(count);
    while out.len() < count.min(total) {
        let b = rng.below(total as u64) as usize;
        if !picked.insert(b) {
            continue;
        }
        let region = regions[b / per];
        let len = [1usize, 2, 3, 4, 4, 4, 8, 16][rng.below(8) as usize];
        let at = b % per * BLOCK + rng.below((BLOCK - len + 1) as u64) as usize;
        let old = &bed.regions[region].m[at..at + len];
        let bytes = old.iter().map(|&o| o ^ (1 + rng.below(255) as u8)).collect();
        out.push(Write { region, at, bytes });
    }
    out
}

fn list(v: &[f64]) -> String {
    v.iter().map(|x| format!("{x:.3}")).collect::<Vec<_>>().join(", ")
}

// ---- Cases ----

/// (b) Every changed block is found once with its bytes, no unchanged block is reported, `R`
/// equals the mirror afterwards; a second compare finds nothing.
fn exact(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    const TILES: usize = 143;
    let mut rng = Rng::new(0xE8AC7);
    let mut writes = random_writes(bed, &BIG, TILES, 2500, &mut rng);
    for &e in &EDGE {
        writes.extend(random_writes(bed, &[e], EDGE_TILES - 1, 300, &mut rng));
    }
    card_writes(gpu, bed, &writes)?;
    let mut pieces: Vec<Piece> = BIG.iter().flat_map(|&i| bed.whole(i, 0..TILES)).collect();
    for &e in &EDGE {
        pieces.extend(bed.whole(e, 0..EDGE_TILES));
    }
    let blocks = pieces.len() * (TILE / BLOCK);
    let o = compare_and_judge(gpu, bed, r, "exact", &pieces, blocks as u32)?;
    r.check(
        "exact: every changed block is found once with the mirror's bytes, and no unchanged block",
        o.ok && o.count == writes.len() as u32,
        format!("{} card writes of 1-16 bytes in {} blocks of {blocks} compared ({} tiles in 9 regions, windows 0 1 2 4 50 51 56 58): {} found", writes.len(), writes.len(), pieces.len(), o.count),
    );
    let o = compare_and_judge(gpu, bed, r, "exact, second compare", &pieces, blocks as u32)?;
    r.check("exact: a second compare of the same blocks finds nothing", o.ok && o.count == 0, format!("{} found", o.count));
    let ok = audit(gpu, bed, r, "exact", &[B0, E1, B2, E51], true)?;
    r.check("exact: R equals the mirror afterwards (B0, B2 and the edge regions, every byte of mirror and R as the model)", ok, "");
    Ok(())
}

/// (c) Scatter records go into the mirror and into `R`: a title-style record is not reported; a
/// mixed dword (the card's bytes 0-1, a record's bytes 2-3) is, with the card's bytes.
fn scatter_records(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    let mut rng = Rng::new(0x5CA7);
    let td = TILE / 4;
    // Title-style records: every mask, first and last dword of tiles, both sides of the window
    // boundary (tiles 7 and 8), and many at random.
    let mut recs = Vec::new();
    let mut used: HashSet<(usize, usize)> = HashSet::new();
    for &e in &EDGE {
        for mask in 1..=15u8 {
            recs.push(Rec { region: e, dword: 2 * td + 64 + usize::from(mask), mask, data: rng.next() as u32 });
        }
        for dword in [2 * td, 3 * td - 1, 7 * td, 8 * td - 1, 8 * td, 9 * td - 1] {
            recs.push(Rec { region: e, dword, mask: 1 + rng.below(15) as u8, data: rng.next() as u32 });
        }
        used.extend(recs.iter().map(|c| (c.region, c.dword)));
        let mut more = 0;
        while more < 20_000 {
            let dword = 2 * td + rng.below(7 * td as u64) as usize;
            if used.insert((e, dword)) {
                recs.push(Rec { region: e, dword, mask: 1 + rng.below(15) as u8, data: rng.next() as u32 });
                more += 1;
            }
        }
    }
    let staged = stage_records(bed, &recs)?;
    gpu.run(LIMIT, |l| record_scatter(bed, l, &staged))?;
    apply_records(bed, &recs);
    let pieces: Vec<Piece> = EDGE.iter().flat_map(|&e| bed.whole(e, 0..EDGE_TILES)).collect();
    let cap = (pieces.len() * (TILE / BLOCK)) as u32;
    let o = compare_and_judge(gpu, bed, r, "scatter_records, title-style records", &pieces, cap)?;
    r.check(
        "scatter_records: title-style records (the scatter pass with the reference) are NOT reported by the compare",
        o.ok && o.count == 0,
        format!("{} records with every mask on tiles 2-8 of both edge regions (windows 0 1 50 51): {} blocks found", recs.len(), o.count),
    );
    let ok = audit(gpu, bed, r, "scatter_records", &EDGE, true)?;
    r.check("scatter_records: the mirror and R both hold the records' bytes, every byte of the edge regions as the model", ok, "");
    // Mixed dwords, in three orders, 512 dwords each on tiles 10, 11, 12.
    const N: usize = 512;
    let orders = ["the card's store, then our record (two lists)", "our record, then the card's store (two lists)", "the card's store, our barrier, our record (one list)"];
    let mut want = 0u32;
    for (k, what) in orders.into_iter().enumerate() {
        let mut writes = Vec::new();
        let mut recs = Vec::new();
        let mut blocks = HashSet::new();
        for &e in &EDGE {
            for i in 0..N {
                let dword = (10 + k) * td + 100 + i * 31;
                let old = &bed.regions[e].m[dword * 4..dword * 4 + 2];
                writes.push(Write { region: e, at: dword * 4, bytes: vec![old[0] ^ 0x5A, old[1] ^ (1 + (i % 255) as u8)] });
                recs.push(Rec { region: e, dword, mask: 0b1100, data: rng.next() as u32 });
                blocks.insert((e, dword * 4 / BLOCK));
            }
        }
        want += blocks.len() as u32;
        let staged = stage_records(bed, &recs)?;
        match k {
            0 => {
                card_writes(gpu, bed, &writes)?;
                gpu.run(LIMIT, |l| record_scatter(bed, l, &staged))?;
            }
            1 => {
                gpu.run(LIMIT, |l| record_scatter(bed, l, &staged))?;
                card_writes(gpu, bed, &writes)?;
            }
            _ => {
                // The card's copies and our records in one list (payload staged by hand).
                let mut payload = Vec::new();
                for w in &writes {
                    payload.extend_from_slice(&w.bytes);
                    payload.extend_from_slice(&[0, 0]);
                }
                bed.up.put(PAYLOAD_AT, &payload)?;
                gpu.run(LIMIT, |l| {
                    bed.scatter.before_plain_copies(l)?;
                    for (i, w) in writes.iter().enumerate() {
                        // SAFETY: live buffers, ranges inside both.
                        unsafe { l.CopyBufferRegion(bed.card.mirror(), bed.regions[w.region].mirror + w.at as u64, &bed.up.res, PAYLOAD_AT + 4 * i as u64, 2) };
                    }
                    bed.scatter.after_plain_copies(l)?;
                    record_scatter(bed, l, &staged)
                })?;
                for w in &writes {
                    bed.regions[w.region].m[w.at..w.at + 2].copy_from_slice(&w.bytes);
                }
            }
        }
        apply_records(bed, &recs);
        let _ = what;
    }
    let o = compare_and_judge(gpu, bed, r, "scatter_records, mixed dwords", &pieces, cap)?;
    r.check(
        "scatter_records: a mixed dword (the card's bytes 0-1, our record's bytes 2-3) IS reported, with the card's bytes and ours",
        o.ok && o.count == want,
        format!("{N} dwords a region in each order ({}): {} blocks found, {want} hold a mixed dword", orders.join("; "), o.count),
    );
    // A record over the whole dword after the card changed it: the title's store is the last
    // one in the mirror and in R; nothing to report.
    let mut writes = Vec::new();
    let mut recs = Vec::new();
    for &e in &EDGE {
        for i in 0..N {
            let dword = 13 * td + 200 + i * 17;
            let old = bed.regions[e].m[dword * 4];
            writes.push(Write { region: e, at: dword * 4, bytes: vec![old ^ 0xFF] });
            recs.push(Rec { region: e, dword, mask: scatter::FULL, data: rng.next() as u32 });
        }
    }
    card_writes(gpu, bed, &writes)?;
    let staged = stage_records(bed, &recs)?;
    gpu.run(LIMIT, |l| record_scatter(bed, l, &staged))?;
    apply_records(bed, &recs);
    let o = compare_and_judge(gpu, bed, r, "scatter_records, whole-dword records over card writes", &pieces, cap)?;
    r.check(
        "scatter_records: a whole-dword record over a dword the card changed leaves nothing to report",
        o.ok && o.count == 0,
        format!("{} dwords: {} blocks found", recs.len(), o.count),
    );
    let ok = audit(gpu, bed, r, "scatter_records, end", &EDGE, true)?;
    r.check("scatter_records: afterwards every byte of the edge regions' mirror and R is as the model", ok, "");
    Ok(())
}

/// (e) A tile with no slot, and a slot not ready, are left out of the entries: a scatter record
/// on a tile whose table entry says "no slot" stores the mirror only; a tile whose slot is filled
/// by harvest 5's sync list is compared from harvest 6 on.
fn no_slot(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    let td = TILE / 4;
    let mut rng = Rng::new(0x0510);
    // Records on the tile with no slot (and one on the tile before it, which has one).
    let mut recs = Vec::new();
    for &e in &EDGE {
        for i in 0..2000 {
            recs.push(Rec { region: e, dword: NO_SLOT_TILE * td + i * 8, mask: 1 + rng.below(15) as u8, data: rng.next() as u32 });
        }
        recs.push(Rec { region: e, dword: NO_SLOT_TILE * td - 1, mask: 0b0110, data: rng.next() as u32 });
    }
    let staged = stage_records(bed, &recs)?;
    gpu.run(LIMIT, |l| record_scatter(bed, l, &staged))?;
    apply_records(bed, &recs);
    let ok = audit(gpu, bed, r, "no_slot", &[B0, E1, E51], true)?;
    r.check(
        "no_slot: records on a tile whose table entry says \"no slot\" store the mirror only (mirror and R of B0 and the edge regions as the model)",
        ok,
        format!("{} records on tile {NO_SLOT_TILE} of both edge regions", recs.len() - 2),
    );
    // Readiness, as the harvest will decide it: tile 13 has a ready slot, tile 14's was filled
    // by the sync list of harvest 5.
    let mut slots = compare::Slots::new(4 * TILE as u64);
    let (mut ready, mut fresh) = (TileRef::default(), TileRef::default());
    ready.whole_send(&mut slots, 3);
    fresh.whole_send(&mut slots, 5);
    let writes: Vec<Write> = EDGE
        .iter()
        .flat_map(|&e| [13usize, 14].map(|tile| Write { region: e, at: tile * TILE + 1000, bytes: vec![bed.regions[e].m[tile * TILE + 1000] ^ 0x81] }))
        .collect();
    card_writes(gpu, bed, &writes)?;
    for (epoch, want) in [(5u64, 1u32), (6, 1)] {
        let mut pieces = Vec::new();
        for &e in &EDGE {
            for (tile, state) in [(13usize, ready), (14, fresh), (NO_SLOT_TILE, TileRef::default())] {
                if state.ready(epoch).is_some() {
                    pieces.push(bed.piece(e, tile, 0, TILE));
                }
            }
        }
        let o = compare_and_judge(gpu, bed, r, &format!("no_slot, harvest {epoch}"), &pieces, 4096)?;
        r.check(
            &format!("no_slot: harvest {epoch}'s compare takes only tiles with a ready slot ({} of 3 a region) and finds their changed block", pieces.len() / 2),
            o.ok && o.count == want * 2 && pieces.len() == if epoch == 5 { 2 } else { 4 },
            format!("{} found (the tile whose slot is filled by harvest 5's sync list is compared from harvest 6 on)", o.count),
        );
    }
    Ok(())
}

/// (f) The first and last block of a tile, a range that starts and ends inside a block, the last
/// tile of a window and the first of the next.
fn edges(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    let flip = |bed: &Bed, region: usize, at: usize| Write { region, at, bytes: vec![bed.regions[region].m[at] ^ 0x3C] };
    let mut writes = Vec::new();
    let mut pieces = Vec::new();
    for &e in &EDGE {
        // Tile 0: its first byte and its last. Tile 7 (the last of its window): its last byte.
        // Tile 8 (the first of the next window): its first byte.
        for at in [0, TILE - 1, 8 * TILE - 1, 8 * TILE] {
            writes.push(flip(bed, e, at));
        }
        // Tile 5, range 300..1000 (blocks 1, 2 and 3): a change in block 0 (outside), in block 1
        // before the range, at the range's last byte, in block 3 behind the range, in block 4.
        for at in [100, 290, 999, 1010, 1100] {
            writes.push(flip(bed, e, 5 * TILE + at));
        }
        for tile in [0, 7, 8] {
            pieces.push(bed.piece(e, tile, 0, TILE));
        }
        pieces.push(bed.piece(e, 5, 300, 1000));
    }
    card_writes(gpu, bed, &writes)?;
    let o = compare_and_judge(gpu, bed, r, "edges", &pieces, 4096)?;
    r.check(
        "edges: the first and last block of a tile, the last tile of a window and the first of the next, and the blocks a range inside blocks touches (reported whole)",
        o.ok && o.count == 2 * (4 + 2),
        format!("{} found, want 6 a region: tile 0 blocks 0 and 255, tile 7 block 255, tile 8 block 0, tile 5 blocks 1 and 3 (range 300..1000); tile 5's blocks 0 and 4 are outside the entry", o.count),
    );
    let rest: Vec<Piece> = EDGE.iter().map(|&e| bed.piece(e, 5, 0, TILE)).collect();
    let o = compare_and_judge(gpu, bed, r, "edges, the rest of tile 5", &rest, 4096)?;
    r.check("edges: the blocks left outside the entry are still different and a later compare of the whole tile finds them", o.ok && o.count == 4, format!("{} found, want 2 a region", o.count));
    Ok(())
}

/// (d) A cap smaller than the changes: exactly cap records come back, the rest are found by the
/// next compares; none lost, none twice.
fn overflow(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    const TILES: usize = 143;
    const CHANGED: usize = 1000;
    const CAP: u32 = 256;
    let mut rng = Rng::new(0x0F10);
    let regions = [B2, E51];
    let mut writes = random_writes(bed, &[B2], TILES, CHANGED - 100, &mut rng);
    writes.extend(random_writes(bed, &[E51], EDGE_TILES - 1, 100, &mut rng));
    card_writes(gpu, bed, &writes)?;
    let mut pieces = bed.whole(B2, 0..TILES);
    pieces.extend(bed.whole(E51, 0..EDGE_TILES));
    let mut left = CHANGED as u32;
    let (mut ok, mut rounds, mut total) = (true, 0, 0);
    let mut detail = Vec::new();
    while left > 0 && rounds < 8 {
        let o = compare_and_judge(gpu, bed, r, &format!("overflow, compare {}", rounds + 1), &pieces, CAP)?;
        ok &= o.ok && o.count == left && o.taken == left.min(CAP);
        detail.push(format!("{} counted / {} taken", o.count, o.taken));
        total += o.taken;
        left = left.saturating_sub(o.taken.max(1));
        rounds += 1;
    }
    r.check(
        "overflow: with a cap below the changes exactly cap records come back, and the next compares find the rest: none lost, none twice",
        ok && total == CHANGED as u32 && rounds == 4,
        format!("{CHANGED} changed blocks in windows 2 and 50-51, cap {CAP}: {}", detail.join(", ")),
    );
    let o = compare_and_judge(gpu, bed, r, "overflow, after the last", &pieces, CAP)?;
    let audited = audit(gpu, bed, r, "overflow", &regions, true)?;
    r.check("overflow: then nothing is left, and R equals the mirror (every byte of both regions)", o.ok && o.count == 0 && audited, format!("{} found", o.count));
    Ok(())
}

/// (a) Card time to compare 64, 256 and 700 MB of mirror spread over the seven large regions,
/// with 0.1 %, 1 % and 10 % of the blocks changed by card writes. Each compare is judged exact
/// too. The 700 MB / 1 % case is held to 2.2 ms with its copy to staging.
fn rate(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    const REPS: usize = 3;
    let mut rng = Rng::new(0x4A7E);
    r.say(format!(
        "info rate: one list a compare: counter set to zero, [stamp] one dispatch a window (7 windows: 0 1 2 4 51 56 58), [stamp] barrier [stamp] copy of the out buffer to readback staging, barrier [stamp]; the cap is twice the changed blocks (the rule's steady state, at most {PROOF_CAP} here; the core's out buffer holds {})",
        compare::CAP_MAX
    ));
    for (tiles, mb) in [(143usize, 64u32), (572, 256), (BIG_TILES, 700)] {
        let pieces: Vec<Piece> = BIG.iter().flat_map(|&i| bed.whole(i, 0..tiles)).collect();
        let blocks = pieces.len() * (TILE / BLOCK);
        let bytes = (blocks * BLOCK) as f64;
        for share in [0.001f64, 0.01, 0.1] {
            let changed = (blocks as f64 * share).round() as usize;
            let cap = ((2 * changed) as u32).clamp(compare::CAP_MIN, PROOF_CAP);
            let (mut dispatch, mut closed, mut whole, mut idle) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            let mut ok = true;
            for rep in 0..REPS {
                let writes = random_writes(bed, &BIG, tiles, changed, &mut rng);
                card_writes(gpu, bed, &writes)?;
                let label = format!("rate {mb} MB {:.1} % rep {}", share * 100.0, rep + 1);
                let o = compare_and_judge(gpu, bed, r, &label, &pieces, cap)?;
                ok &= o.ok && o.count == changed as u32;
                dispatch.push(o.ms[0]);
                closed.push(o.ms[1]);
                whole.push(o.ms[2]);
                // Nothing changed since: the compare alone (and the proof that R took the blocks).
                let o = compare_and_judge(gpu, bed, r, &format!("{label}, again"), &pieces, cap)?;
                ok &= o.ok && o.count == 0;
                idle.push(o.ms[1]);
            }
            let what = format!("{mb} MB ({:.1} MB, {} tiles, {blocks} blocks) with {:.1} % of the blocks changed ({changed})", bytes / 1e6, pieces.len(), share * 100.0);
            r.check(&format!("rate: {what}: every compare exact, and a second finds nothing"), ok, format!("{REPS} rounds, cap {cap}"));
            let lists = [list(&dispatch), list(&closed), list(&whole), list(&idle)];
            let (d, c, w, i) = (median(&mut dispatch), median(&mut closed), median(&mut whole), median(&mut idle));
            let gbs = |ms: f64| bytes / 1e9 / (ms / 1000.0).max(1e-9);
            r.say(format!(
                "info rate: {what}: compare (dispatches to the barrier behind them) ms [{}] median {c:.3} ms = {:.1} GB/s of mirror compared (dispatches alone [{}] median {d:.3}); with the copy of {:.2} MB to staging ms [{}] median {w:.3} ms = {:.1} GB/s; with nothing changed ms [{}] median {i:.3}",
                lists[1],
                gbs(c),
                lists[0],
                compare::out_bytes(cap) as f64 / 1e6,
                lists[2],
                gbs(w),
                lists[3],
            ));
            if mb == 700 && share == 0.01 {
                r.say(format!("info rate: the 700 MB / 1 % case against the {BAR_MS} ms line: compare alone {c:.3} ms ({}), with the copy to staging {w:.3} ms", if c <= BAR_MS { "within" } else { "OVER" }));
                r.check(
                    &format!("rate: 700 MB with 1 % of the blocks changed compares within {BAR_MS} ms of card time, its copy to staging included (median of {REPS})"),
                    w <= BAR_MS,
                    format!("{w:.3} ms with the copy ({c:.3} ms the compare alone)"),
                );
            }
        }
    }
    Ok(())
}

/// The shader's variants side by side (step 3): each is judged exact on a case with edges and an
/// overflow, then timed on 256 MB and 700 MB with 1 % of the blocks changed (every timed compare
/// judged exact too, and a second one that must find nothing). The pass is left on the variant it
/// started with.
fn variants(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    const REPS: usize = 3;
    let names = compare::Pass::variants();
    let started_with = bed.pass.variant();
    let mut rng = Rng::new(0x7A71);
    for (v, name) in names.iter().enumerate() {
        r.say(format!("info variants: {name}{}", if v == started_with { " (the pass's own)" } else { "" }));
    }
    // Exact, each variant: the edge regions with ranges inside blocks, a window's last tile and
    // the next one's first, and a cap below the changes.
    let mut made = Vec::new();
    for v in 0..names.len() {
        match bed.pass.set_variant(v) {
            Ok(()) => made.push(v),
            Err(e) => {
                r.check(&format!("variants: variant {v} is made"), false, e);
                continue;
            }
        }
        let mut writes = Vec::new();
        let mut pieces = Vec::new();
        for &e in &EDGE {
            writes.extend(random_writes(bed, &[e], EDGE_TILES - 1, 700, &mut rng));
            for at in [0, TILE - 1, 8 * TILE - 1, 8 * TILE] {
                let old = bed.regions[e].m[at];
                if !writes.iter().any(|w| w.region == e && w.at / BLOCK == at / BLOCK) {
                    writes.push(Write { region: e, at, bytes: vec![old ^ 0x77] });
                }
            }
            pieces.extend(bed.whole(e, 0..5));
            pieces.push(bed.piece(e, 5, 300, 1000));
            pieces.push(bed.piece(e, 5, 40_000, 40_001));
            pieces.extend(bed.whole(e, 6..EDGE_TILES));
        }
        card_writes(gpu, bed, &writes)?;
        let (mut ok, mut rounds, mut total) = (true, 0, 0u32);
        loop {
            let o = compare_and_judge(gpu, bed, r, &format!("variants, variant {v}, compare {}", rounds + 1), &pieces, 512)?;
            ok &= o.ok;
            total += o.taken;
            rounds += 1;
            if o.count <= 512 || rounds >= 8 {
                break;
            }
        }
        // What the partial entries of tile 5 left out, and then nothing.
        let rest: Vec<Piece> = EDGE.iter().flat_map(|&e| bed.whole(e, 0..EDGE_TILES)).collect();
        let o = compare_and_judge(gpu, bed, r, &format!("variants, variant {v}, the rest"), &rest, 4096)?;
        let again = compare_and_judge(gpu, bed, r, &format!("variants, variant {v}, again"), &rest, 4096)?;
        let audited = audit(gpu, bed, r, &format!("variants, variant {v}"), &EDGE, true)?;
        r.check(
            &format!("variants: variant {v} is exact (edges, ranges inside blocks, a cap below the changes; then nothing left; mirror and R as the model)"),
            ok && o.ok && again.ok && again.count == 0 && audited && total + o.taken == writes.len() as u32 && rounds >= 2,
            format!("{} changed blocks: {total} in {rounds} compares of cap 512, {} in the rest", writes.len(), o.taken),
        );
    }
    // Timed.
    for (tiles, mb) in [(572usize, 256u32), (BIG_TILES, 700)] {
        let pieces: Vec<Piece> = BIG.iter().flat_map(|&i| bed.whole(i, 0..tiles)).collect();
        let blocks = pieces.len() * (TILE / BLOCK);
        let bytes = (blocks * BLOCK) as f64;
        let changed = blocks / 100;
        let cap = ((2 * changed) as u32).clamp(compare::CAP_MIN, PROOF_CAP);
        let mut best = (f64::MAX, 0);
        let mut row = Vec::new();
        for &v in &made {
            bed.pass.set_variant(v)?;
            let (mut closed, mut whole, mut idle) = (Vec::new(), Vec::new(), Vec::new());
            let mut ok = true;
            for rep in 0..REPS {
                let writes = random_writes(bed, &BIG, tiles, changed, &mut rng);
                card_writes(gpu, bed, &writes)?;
                let label = format!("variants {mb} MB variant {v} rep {}", rep + 1);
                let o = compare_and_judge(gpu, bed, r, &label, &pieces, cap)?;
                ok &= o.ok && o.count == changed as u32;
                closed.push(o.ms[1]);
                whole.push(o.ms[2]);
                let o = compare_and_judge(gpu, bed, r, &format!("{label}, again"), &pieces, cap)?;
                ok &= o.ok && o.count == 0;
                idle.push(o.ms[1]);
            }
            let lists = [list(&closed), list(&whole), list(&idle)];
            let (c, w, i) = (median(&mut closed), median(&mut whole), median(&mut idle));
            r.check(&format!("variants: {mb} MB / 1 %: variant {v} exact in every compare"), ok, format!("{REPS} rounds"));
            r.say(format!(
                "info variants: {mb} MB / 1 % ({changed} blocks), variant {v}: compare ms [{}] median {c:.3} = {:.1} GB/s of mirror; with the copy to staging [{}] median {w:.3}; nothing changed [{}] median {i:.3}",
                lists[0],
                bytes / 1e9 / (c / 1000.0).max(1e-9),
                lists[1],
                lists[2],
            ));
            row.push(format!("{v}: {c:.3}"));
            if c < best.0 {
                best = (c, v);
            }
        }
        r.say(format!(
            "info variants: {mb} MB / 1 %, compare ms by variant: {} | fastest: variant {} ({:.3} ms; the {BAR_MS} ms line is for 700 MB) = {}",
            row.join(", "),
            best.1,
            best.0,
            names[best.1]
        ));
    }
    bed.pass.set_variant(started_with)?;
    Ok(())
}

/// Every byte of the mirror and of `R`, all nine regions, against the models (so a store that
/// strayed in any case shows), and one compare of everything that must find nothing.
fn last_audit(gpu: &Gpu, bed: &mut Bed, r: &mut Report) -> R<()> {
    let all: Vec<usize> = (0..bed.regions.len()).collect();
    let pieces: Vec<Piece> = all.iter().flat_map(|&i| bed.whole(i, 0..bed.regions[i].tiles)).collect();
    let o = compare_and_judge(gpu, bed, r, "last audit, compare of everything", &pieces, 4096)?;
    r.check("last audit: a compare of every tile with a slot finds nothing", o.ok && o.count == 0, format!("{} tiles, {} found", pieces.len(), o.count));
    let ok = audit(gpu, bed, r, "last audit", &all, true)?;
    r.check(
        "last audit: every byte of the mirror and of R in all nine regions is as the model",
        ok,
        format!("{} tiles", bed.regions.iter().map(|g| g.tiles).sum::<usize>()),
    );
    Ok(())
}
