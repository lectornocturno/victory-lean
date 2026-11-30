//! The memory spine (`victory-gpu2::memory`) on the real host stack: synthetic title memory (watched
//! allocations and section views), told to the spine as the OS layer would tell it, harvested in
//! "batches" (`cycle`), and read back from the mirror. No title data.
//!
//! Tests: `alias`, `remap`, `mixed_page`, `same_value_rewrite`, `copy_order`, `value_later_list`,
//! `out_of_order`, `decommit`, `budget`.
//!
//! The sync mode is the game's switch (`VICTORY_SCATTER`, read by `card::init`): `0`, a harvest's
//! runs on card tiles are one copy each; `1` (table windows) or `root`, runs of at most 256 bytes go
//! through the scatter pass. The proof says which ran, and with the pass on it checks that the
//! card-tile cases really went through it (their title stores are short runs: the patterns of two
//! tags differ in one byte a dword).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use victory_gpu2::budget::{Counter, total};
use victory_gpu2::memory::HarvestEpoch;
use victory_gpu2::memory::card::{self, Card, CopyRoute};
use victory_gpu2::memory::{
    card_writes, harvested, landed, locate, make_resident, must_read_back, narrow, readback, readback_done, request_harvest,
    take_harvest, title_memory_allocated,
    title_memory_remapped, title_memory_remapping, title_memory_unmapping, title_memory_view,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Memory::*;
use windows::core::PCWSTR;

use super::{LIMIT, Options, compare, pattern, probe};
use crate::Report;
use crate::gpu::{Gpu, Program, R, transition};
use crate::program::{GROUP, Read, copy};

const KIB: usize = 1024;
const TILE: usize = 64 * KIB;
const MIB: usize = 1 << 20;
const WRITE_WATCH: u32 = 0x0020_0000;

/// Harvests taken (for the budget line).
static CYCLES: AtomicU64 = AtomicU64::new(0);

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("spine");
    let (card, prog) = match setup(gpu) {
        Ok(x) => x,
        Err(e) => {
            r.check("setup", false, e);
            return r;
        }
    };
    let asked = Card::scatter_asked();
    r.say(format!(
        "info sync mode: {} (VICTORY_SCATTER={})",
        card.sync_mode(),
        std::env::var("VICTORY_SCATTER").unwrap_or_else(|_| "(not set)".into())
    ));
    // (Asked in any spelling: a value the core does not know leaves the pass off, and the proof
    // must not then pass in copies mode as if it had run.)
    r.check(
        "mode: the scatter pass runs when VICTORY_SCATTER asks for it (any value but empty or 0)",
        !asked || card.sync_mode() != "copies",
        format!("{} (VICTORY_SCATTER={:?})", card.sync_mode(), std::env::var("VICTORY_SCATTER").unwrap_or_default()),
    );
    // How card results come back: found by the card-side compare, or whole ranges.
    r.say(format!(
        "info readback mode: {} (VICTORY_COMPARE={})",
        card.readback_mode(),
        std::env::var("VICTORY_COMPARE").unwrap_or_else(|_| "(not set)".into())
    ));
    r.check(
        "mode: the card-side compare runs when VICTORY_COMPARE=1",
        !Card::compare_asked() || card.readback_mode() == "compare",
        format!("{} (compare_fallbacks {})", card.readback_mode(), total(Counter::CompareFallbacks)),
    );
    let tests: [(&str, fn(&Gpu, &Program, &Card, &mut Report) -> R<()>); 9] = [
        ("alias", alias),
        ("remap", remap),
        ("mixed_page", mixed_page),
        ("same_value_rewrite", same_value_rewrite),
        ("harvest_readback", harvest_readback),
        ("copy_order", copy_order),
        ("value_later_list", value_later_list),
        ("out_of_order", out_of_order),
        ("decommit", decommit),
    ];
    for (name, f) in tests {
        let records = total(Counter::ScatterRecords);
        if let Err(e) = f(gpu, &prog, card, &mut r) {
            r.check(name, false, e);
        }
        // The cases with title stores to card-written tiles (`copy_order` has none: its card tiles
        // are written by card-side copies only).
        if card.sync_mode() != "copies" && matches!(name, "mixed_page" | "same_value_rewrite" | "value_later_list") {
            let n = total(Counter::ScatterRecords) - records;
            r.check(&format!("{name}: its title stores went through the scatter pass"), n > 0, format!("{n} records"));
        }
        if let Some(e) = gpu.removed() {
            r.check(name, false, format!("device removed: {e}"));
            return r;
        }
    }
    budget(&mut r);
    r
}

fn setup(gpu: &Gpu) -> R<(&'static Card, Program)> {
    let card = card::init(&gpu.dev, &gpu.queue, 1 << 30)?;
    Ok((card, gpu.program(&copy(Read::Raw))?))
}

// ---- Title memory, as the OS layer makes it ----

/// Write-watched title memory, told to the spine.
fn watched(bytes: usize) -> R<usize> {
    // SAFETY: a fresh allocation.
    let p = unsafe {
        VirtualAlloc(None, bytes, MEM_RESERVE | MEM_COMMIT | VIRTUAL_ALLOCATION_TYPE(WRITE_WATCH), PAGE_READWRITE)
    };
    if p.is_null() {
        return Err("VirtualAlloc (write watch) failed".into());
    }
    title_memory_allocated(p as usize, bytes);
    if !make_resident(p as u64, bytes as u64) {
        return Err("make_resident refused the watched allocation".into());
    }
    Ok(p as usize)
}

/// A pagefile-backed section.
fn section(bytes: usize) -> R<HANDLE> {
    // SAFETY: plain call.
    unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            None,
            PAGE_READWRITE,
            (bytes as u64 >> 32) as u32,
            bytes as u32,
            PCWSTR::null(),
        )
    }
    .map_err(|e| format!("CreateFileMappingW: {e}"))
}

/// A view of `len` bytes of `section` from `offset`, at `base` if given (0: not placed).
fn map(section: HANDLE, offset: u64, len: usize, base: Option<usize>) -> usize {
    // SAFETY: plain calls; a base is only a request.
    unsafe {
        MapViewOfFileEx(
            section,
            FILE_MAP_ALL_ACCESS,
            (offset >> 32) as u32,
            offset as u32,
            len,
            base.map(|b| b as *const _),
        )
        .Value as usize
    }
}

/// Dwords `first..first + n` of pattern `tag`, stored at byte `at + 4 * first` (CPU stores: write
/// watching and the guards see them).
fn put(at: usize, tag: u32, first: u32, n: u32) {
    for i in first..first + n {
        // SAFETY: inside memory the test made and mapped.
        unsafe { ((at + 4 * i as usize) as *mut u32).write_volatile(pattern(tag, i)) };
    }
}

fn want(tag: u32, first: u32, n: u32) -> Vec<u32> {
    (first..first + n).map(|i| pattern(tag, i)).collect()
}

fn offset(at: usize, len: usize) -> R<u64> {
    locate(at as u64, len as u64).map(|m| m.offset).ok_or_else(|| format!("{at:#x}+{len:#x} is not mirrored"))
}

/// `n` dwords of the mirror from byte `offset`, as a shader reads them.
fn mirror(gpu: &Gpu, prog: &Program, card: &Card, offset: u64, n: u32) -> R<Vec<u32>> {
    gpu.raw_srv(0, card.mirror(), offset, u64::from(n) * 4);
    probe(gpu, prog, 0, n)
}

fn verify(r: &mut Report, what: &str, got: &[u32], want: &[u32]) {
    let (bad, detail) = compare(got, want);
    r.check(what, bad == 0, detail);
}

// ---- One batch ----

/// One "batch": harvest (waited for), its sync lists first on the queue, then the test's list, wait,
/// then the landing. Returns the take's `through`, for the batch's readback landings.
fn cycle(gpu: &Gpu, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R<()>) -> R<HarvestEpoch> {
    cycle_landing(gpu, f, || {})
}

/// [`cycle`], with `before` run at this batch's landing before its own `landed` (an earlier batch's
/// readback landings, in send order).
fn cycle_landing(gpu: &Gpu, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R<()>, before: impl FnOnce()) -> R<HarvestEpoch> {
    let e = request_harvest();
    let start = Instant::now();
    while !harvested(e) {
        if start.elapsed() > Duration::from_secs(5) {
            return Err("harvest not done in 5 s".into());
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    CYCLES.fetch_add(1, Relaxed);
    let h = take_harvest(e).ok_or("harvest not handed over")?;
    gpu.execute(&h.work.host);
    gpu.run(LIMIT, f)?;
    before();
    landed(e);
    let through = h.through;
    drop(h);
    Ok(through)
}

/// A read of the mirror recorded in a list: `n` dwords from `offset` through the view table
/// `table`, into its own output, copied to its readback.
struct Reader {
    table: u32,
    n: u32,
    out: ID3D12Resource,
    rb: ID3D12Resource,
}

impl Reader {
    fn new(gpu: &Gpu, card: &Card, table: u32, offset: u64, n: u32) -> R<Reader> {
        let bytes = u64::from(n) * 4;
        let out = gpu.card_buffer(bytes.next_multiple_of(256))?;
        gpu.raw_srv(table, card.mirror(), offset, bytes);
        gpu.raw_uav(table + 1, &out, 0, bytes);
        Ok(Reader { table, n, out, rb: gpu.readback(bytes)? })
    }

    fn record(&self, gpu: &Gpu, prog: &Program, l: &ID3D12GraphicsCommandList) {
        gpu.dispatch(l, prog, self.table, self.n.div_ceil(GROUP));
        // SAFETY: live resources.
        unsafe {
            l.ResourceBarrier(&[transition(
                &self.out,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            l.CopyBufferRegion(&self.rb, 0, &self.out, 0, u64::from(self.n) * 4);
        }
    }

    fn get(&self, gpu: &Gpu) -> R<Vec<u32>> {
        gpu.read(&self.rb, 0, self.n as usize)
    }
}

// ---- Tests ----

/// Two views of one section: a CPU write through view 1 shows in view 2's tiles.
fn alias(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    const LEN: usize = 4 * TILE;
    const DW: u32 = (LEN / 4) as u32;
    let sec = section(LEN)?;
    let (v1, v2) = (map(sec, 0, LEN, None), map(sec, 0, LEN, None));
    if v1 == 0 || v2 == 0 || v1 == v2 {
        return Err(format!("views not mapped ({v1:#x}, {v2:#x})"));
    }
    put(v1, 0xA1, 0, DW);
    {
        let _remapping = title_memory_remapping();
        title_memory_view(v1, LEN, sec.0 as usize, 0);
        title_memory_view(v2, LEN, sec.0 as usize, 0);
    }
    let resident = make_resident(v1 as u64, LEN as u64) && make_resident(v2 as u64, LEN as u64);
    r.check("alias: both views resident", resident, "");
    cycle(gpu, |_| Ok(()))?;
    let (o1, o2) = (offset(v1, LEN)?, offset(v2, LEN)?);
    r.check("alias: the views are separate mirror regions", o1 != o2, format!("{o1:#x} {o2:#x}"));
    verify(r, "alias: first upload, view 1", &mirror(gpu, prog, card, o1, DW)?, &want(0xA1, 0, DW));
    verify(r, "alias: first upload, view 2", &mirror(gpu, prog, card, o2, DW)?, &want(0xA1, 0, DW));

    // Page 2 (tile 2), through view 1: the write faults into the guard handler and goes through.
    let page = 2 * (TILE / 4) as u32;
    put(v1, 0xB2, page, (TILE / 4) as u32);
    // SAFETY: mapped memory.
    let read_back = unsafe { ((v1 + 4 * page as usize) as *const u32).read_volatile() };
    r.check("alias: CPU write through view 1 went through", read_back == pattern(0xB2, page), "");
    // SAFETY: mapped memory (the other view shows the same page).
    let other = unsafe { ((v2 + 4 * page as usize) as *const u32).read_volatile() };
    r.check("alias: view 2 shows the written page", other == pattern(0xB2, page), "");
    let before = total(Counter::PageCopyBytes);
    cycle(gpu, |_| Ok(()))?;
    let sent = total(Counter::PageCopyBytes) - before;
    r.check("alias: only the written page went up, at both addresses", sent == 2 * TILE as u64, format!("{sent} bytes"));
    let mut expect = want(0xA1, 0, DW);
    expect[page as usize..page as usize + TILE / 4].copy_from_slice(&want(0xB2, page, (TILE / 4) as u32));
    verify(r, "alias: after the write, view 2's tiles", &mirror(gpu, prog, card, o2, DW)?, &expect);
    verify(r, "alias: after the write, view 1's tiles", &mirror(gpu, prog, card, o1, DW)?, &expect);
    Ok(())
}

/// A view unmapped and mapped again at the same address on another section page.
fn remap(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    const DW: u32 = (TILE / 4) as u32;
    let sec = section(2 * TILE)?;
    // Fill both pages through a scratch view the spine is never told about.
    let scratch = map(sec, 0, 2 * TILE, None);
    if scratch == 0 {
        return Err("scratch view not mapped".into());
    }
    put(scratch, 0xC1, 0, DW);
    put(scratch + TILE, 0xC2, 0, DW);
    let v = map(sec, 0, TILE, None);
    if v == 0 {
        return Err("view not mapped".into());
    }
    {
        let _remapping = title_memory_remapping();
        title_memory_view(v, TILE, sec.0 as usize, 0);
    }
    r.check("remap: resident", make_resident(v as u64, TILE as u64), "");
    cycle(gpu, |_| Ok(()))?;
    let o = offset(v, TILE)?;
    verify(r, "remap: page X", &mirror(gpu, prog, card, o, DW)?, &want(0xC1, 0, DW));

    let again;
    {
        let _remapping = title_memory_remapping();
        title_memory_unmapping(v, TILE);
        // SAFETY: the view is ours.
        let unmapped = unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: v as *mut _ }) }.is_ok();
        again = if unmapped { map(sec, TILE as u64, TILE, Some(v)) } else { 0 };
        if again == v {
            title_memory_remapped(v, TILE);
            title_memory_view(v, TILE, sec.0 as usize, TILE as u64);
        }
    }
    if again != v {
        // (MapViewOfFile3 with placeholders would hold the address; not needed so far.)
        return Err(format!("the address could not be reused (got {again:#x}, wanted {v:#x}); use placeholders"));
    }
    cycle(gpu, |_| Ok(()))?;
    verify(r, "remap: page Y at the same address", &mirror(gpu, prog, card, offset(v, TILE)?, DW)?, &want(0xC2, 0, DW));
    // SAFETY: handle and view are ours.
    unsafe {
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: scratch as *mut _ });
        let _ = CloseHandle(sec);
    }
    Ok(())
}

/// One tile the card writes in part (bytes 1024..2048, mirror only) and the CPU in another (0..512).
fn mixed_page(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    const DW: u32 = (TILE / 4) as u32;
    let at = watched(TILE)?;
    put(at, 0xA3, 0, DW);
    cycle(gpu, |_| Ok(()))?;
    card_writes(at as u64, TILE as u64);
    let o = offset(at, TILE)?;
    // The list writes pattern C into the mirror only.
    let c = want(0xC3, 256, 256);
    let up = gpu.upload(&c)?;
    cycle(gpu, |l| {
        // SAFETY: live resources, in range (from a common-state buffer: promoted).
        unsafe { l.CopyBufferRegion(card.mirror(), o + 1024, &up, 0, 1024) };
        Ok(())
    })?;
    // The CPU writes B at [0, 512) of title memory.
    put(at, 0xB3, 0, 128);
    cycle(gpu, |_| Ok(()))?;
    let mut expect = want(0xA3, 0, DW);
    expect[..128].copy_from_slice(&want(0xB3, 0, 128));
    expect[256..512].copy_from_slice(&c);
    verify(r, "mixed_page: B at [0,512), C at [1024,2048), A elsewhere", &mirror(gpu, prog, card, o, DW)?, &expect);
    Ok(())
}

/// A card-written tile the title resets each "frame" to the bytes it held before the card wrote them
/// (a counter back to its old value, a memset): the next list must read the title's store, not the
/// card's. A diff against the bytes last sent alone cannot see such a store (2.4's open risk); the
/// card's results are read back (a written entry) and the landing stores what the card changed into
/// title memory and "last sent" (digest section 17). Each round the title also stores a new value,
/// while the batch "runs" (before the landing), to a dword the card did not change: the landing must
/// keep it. In odd rounds another harvest (an empty batch) sends that store before the landing: the
/// landing must still keep it, and the card's results must reach title memory.
fn same_value_rewrite(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    const DW: u32 = (TILE / 4) as u32;
    const ROUNDS: u32 = 8;
    let at = watched(TILE)?;
    put(at, 0xA4, 0, DW);
    cycle(gpu, |_| Ok(()))?;
    card_writes(at as u64, TILE as u64);
    r.check("same_value_rewrite: card-written private memory is read back", must_read_back(at as u64, TILE as u64), "");
    let entry = readback::written(at as u64, TILE as u64).ok_or("readback list full")?;
    cycle(gpu, |_| Ok(()))?;
    let (mut bad, mut first) = (0, String::new());
    let mut expect = want(0xA4, 0, DW);
    for round in 0..ROUNDS {
        // The card writes a "counter" (dword 0) and a run (bytes 1024..2048, page 0) and one dword of
        // page 3, in the mirror only.
        let counter = [round + 1];
        let run = want(0xC4 + round, 256, 256);
        let lone = [0xDEAD_0000 | round];
        let (up0, up1, up2) = (gpu.upload(&counter)?, gpu.upload(&run)?, gpu.upload(&lone)?);
        let o = offset(at, TILE)?;
        let through = cycle(gpu, |l| {
            // SAFETY: live resources, in range (from common-state buffers: promoted).
            unsafe {
                l.CopyBufferRegion(card.mirror(), o, &up0, 0, 4);
                l.CopyBufferRegion(card.mirror(), o + 1024, &up1, 0, 1024);
                l.CopyBufferRegion(card.mirror(), o + 3 * 4096 + 64, &up2, 0, 4);
            }
            // The card's results to staging at the end of the list (its written entry).
            card.record_readback(l, entry)
        })?;
        // The title stores to a dword the card did not change, before the landing.
        put(at, 0xE4 + round, 2 * 1024, 1);
        expect[2 * 1024] = pattern(0xE4 + round, 2 * 1024);
        if round % 2 == 1 {
            // The next batch's harvest goes before this batch lands; this landing comes first at the
            // next batch's landing (send order).
            cycle_landing(gpu, |_| Ok(()), || readback::land(entry, through))?;
        } else {
            readback::land(entry, through);
        }
        // SAFETY: inside the watched allocation.
        let (c0, c3, e2) = unsafe {
            (
                (at as *const u32).read_volatile(),
                ((at + 3 * 4096 + 64) as *const u32).read_volatile(),
                ((at + 8192) as *const u32).read_volatile(),
            )
        };
        if (c0, c3, e2) != (round + 1, lone[0], pattern(0xE4 + round, 2 * 1024)) {
            bad += 1;
            if first.is_empty() {
                first = format!("round {round}: title memory after the landing {c0:#x} {c3:#x} {e2:#x}");
            }
        }
        // The title stores back exactly what it held: the counter's reset value, the run, the dword.
        put(at, 0xA4, 0, 1);
        put(at, 0xA4, 256, 256);
        put(at, 0xA4, 3 * 1024 + 16, 1);
        // The next list reads the tile.
        let o = offset(at, TILE)?;
        let rd = Reader::new(gpu, card, 0, o, DW)?;
        cycle(gpu, |l| {
            rd.record(gpu, prog, l);
            Ok(())
        })?;
        let got = rd.get(gpu)?;
        let (n, detail) = compare(&got, &expect);
        if n != 0 {
            bad += 1;
            if first.is_empty() {
                first = format!("round {round}: {detail}");
            }
        }
    }
    r.check(
        "same_value_rewrite: the title's same-value stores win over the card's",
        bad == 0,
        if bad == 0 { format!("{ROUNDS} rounds ok") } else { format!("{bad} of {ROUNDS} rounds wrong; {first}") },
    );
    readback::release(entry);
    Ok(())
}

/// [`cycle`], as the line does it for a harvest that carries readback entries (the narrow readback:
/// the ranges handed over at the last send): its card work is sent, then its entries land with
/// their `through`, then the harvest's `landed`, then the entries go. How many entries landed.
fn cycle_readbacks(gpu: &Gpu, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R<()>) -> R<usize> {
    let e = request_harvest();
    let start = Instant::now();
    while !harvested(e) {
        if start.elapsed() > Duration::from_secs(5) {
            return Err("harvest not done in 5 s".into());
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    CYCLES.fetch_add(1, Relaxed);
    let h = take_harvest(e).ok_or("harvest not handed over")?;
    gpu.execute(&h.work.host);
    gpu.run(LIMIT, f)?;
    for &(i, through) in &h.readbacks {
        readback::land(i, through);
    }
    landed(e);
    for &(i, _) in &h.readbacks {
        readback_done(i);
    }
    Ok(h.readbacks.len())
}

/// [`same_value_rewrite`] through the harvest's own readback (2.8's narrow readback; with
/// `VICTORY_COMPARE=1` the card-side compare): a batch writes a counter, a run and a lone dword of
/// a card-written tile in the mirror, and its written range is handed over at its send, as the
/// line does. The next harvest reads it back (a compare of the tile against the reference, or the
/// whole range), the landing stores the card's bytes into title memory and keeps a title store
/// made meanwhile; then the title stores back the old values and the next list must read them.
/// A second tile is handed too and never written by the card: nothing may land there. In odd
/// rounds the range is handed as two ranges that touch inside one block.
fn harvest_readback(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    const DW: u32 = (TILE / 4) as u32;
    const ROUNDS: u32 = 8;
    let at = watched(2 * TILE)?;
    put(at, 0xA7, 0, 2 * DW);
    cycle(gpu, |_| Ok(()))?;
    card_writes(at as u64, 2 * TILE as u64);
    // The whole send (with the compare on: the tiles' slots are filled by this list).
    cycle(gpu, |_| Ok(()))?;
    let (found0, stored0, bytes0) = (total(Counter::CompareBlocksFound), total(Counter::ReadbackStoredBytes), total(Counter::ReadbackBytes));
    let (mut bad, mut first) = (0, String::new());
    let mut expect = want(0xA7, 0, DW);
    let mut entries = 0;
    for round in 0..ROUNDS {
        let counter = [round + 1];
        let run = want(0xC7 + round, 256, 256);
        let lone = [0xBEEF_0000 | round];
        let (up0, up1, up2) = (gpu.upload(&counter)?, gpu.upload(&run)?, gpu.upload(&lone)?);
        let o = offset(at, TILE)?;
        // The batch: the card's stores, in the mirror only.
        cycle(gpu, |l| {
            // SAFETY: live resources, in range (from common-state buffers: promoted).
            unsafe {
                l.CopyBufferRegion(card.mirror(), o, &up0, 0, 4);
                l.CopyBufferRegion(card.mirror(), o + 1024, &up1, 0, 1024);
                l.CopyBufferRegion(card.mirror(), o + 3 * 4096 + 64, &up2, 0, 4);
            }
            Ok(())
        })?;
        // Its written ranges, handed over at its send.
        let a = at as u64;
        let ranges = if round % 2 == 1 { vec![(a, 1100), (a + 1100, 2 * TILE as u64 - 1100)] } else { vec![(a, 2 * TILE as u64)] };
        narrow::handed([std::sync::Arc::new(ranges)]);
        // The title stores to a dword the card did not change, before the landing.
        put(at, 0xE7 + round, 2 * 1024, 1);
        expect[2 * 1024] = pattern(0xE7 + round, 2 * 1024);
        // The next batch: its harvest reads the range back, and the entries land.
        entries += cycle_readbacks(gpu, |_| Ok(()))?;
        // SAFETY: inside the watched allocation.
        let (c0, c3, e2, run_first, other) = unsafe {
            (
                (at as *const u32).read_volatile(),
                ((at + 3 * 4096 + 64) as *const u32).read_volatile(),
                ((at + 8192) as *const u32).read_volatile(),
                ((at + 1024) as *const u32).read_volatile(),
                ((at + TILE + 64) as *const u32).read_volatile(),
            )
        };
        if (c0, c3, e2, run_first, other) != (round + 1, lone[0], pattern(0xE7 + round, 2 * 1024), run[0], pattern(0xA7, DW + 16)) {
            bad += 1;
            if first.is_empty() {
                first = format!(
                    "round {round}: title memory after the landing: counter {c0:#x} (want {:#x}), lone {c3:#x} (want {:#x}), the title's own store {e2:#x}, the run's first dword {run_first:#x} (want {:#x}), the second tile {other:#x}",
                    round + 1,
                    lone[0],
                    run[0]
                );
            }
        }
        // The title stores back exactly what it held.
        put(at, 0xA7, 0, 1);
        put(at, 0xA7, 256, 256);
        put(at, 0xA7, 3 * 1024 + 16, 1);
        let o = offset(at, TILE)?;
        let rd = Reader::new(gpu, card, 0, o, DW)?;
        cycle(gpu, |l| {
            rd.record(gpu, prog, l);
            Ok(())
        })?;
        let (n, detail) = compare(&rd.get(gpu)?, &expect);
        if n != 0 {
            bad += 1;
            if first.is_empty() {
                first = format!("round {round}: the next list read the tile: {detail}");
            }
        }
    }
    let (found, stored, bytes) = (total(Counter::CompareBlocksFound) - found0, total(Counter::ReadbackStoredBytes) - stored0, total(Counter::ReadbackBytes) - bytes0);
    r.check(
        "harvest_readback: card results handed at the send land through the harvest's readback, and the title's same-value stores win",
        bad == 0 && entries > 0,
        if bad == 0 {
            format!("{ROUNDS} rounds ok; {entries} entries landed, {bytes} bytes copied to staging, {stored} bytes stored into title memory, compare_blocks_found {found} ({})", card.readback_mode())
        } else {
            format!("{bad} of {} checks wrong; {first}", 2 * ROUNDS)
        },
    );
    if card.readback_mode() == "compare" {
        // 6 blocks a round: the counter's, the run's four, the lone dword's.
        r.check(
            "harvest_readback: the compare found the card's blocks and only those were copied back",
            found == u64::from(6 * ROUNDS) && bytes < u64::from(2 * ROUNDS) * TILE as u64,
            format!("{found} blocks found (want {}), {bytes} bytes copied to staging (two whole tiles a round would be {})", 6 * ROUNDS, 2 * ROUNDS as usize * TILE),
        );
    }
    Ok(())
}

/// Card-side copies chained in one list, each read in order with the copies.
fn copy_order(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    const DW: u32 = (MIB / 4) as u32;
    let at = watched(3 * MIB)?;
    let (a, b, c) = (at as u64, (at + MIB) as u64, (at + 2 * MIB) as u64);
    let ob = offset(at + MIB, MIB)?;
    let (r1, r2) = (Reader::new(gpu, card, 0, ob, DW)?, Reader::new(gpu, card, 2, ob, DW)?);
    let (mut bad, mut wrong_route) = (0, 0);
    let mut first = String::new();
    for it in 0..16u32 {
        let (ta, tc) = (0x10 + it, 0x50 + it);
        put(at, ta, 0, DW);
        put(at + 2 * MIB, tc, 0, DW);
        let mut routes = Vec::new();
        let through = cycle(gpu, |l| {
            routes.push(card.record_copy(l, b, a, MIB as u64)?);
            r1.record(gpu, prog, l);
            routes.push(card.record_copy(l, b, c, MIB as u64)?);
            r2.record(gpu, prog, l);
            Ok(())
        })?;
        wrong_route += routes.iter().filter(|x| !matches!(x, CopyRoute::Card(_))).count();
        for route in &routes {
            if let CopyRoute::Card(i) = *route {
                readback::land(i, through);
                readback::release(i);
            }
        }
        for (name, got, w) in [("A->B read", r1.get(gpu)?, ta), ("C->B read", r2.get(gpu)?, tc)] {
            let (n, d) = compare(&got, &want(w, 0, DW));
            if n != 0 {
                bad += 1;
                if first.is_empty() {
                    first = format!("iteration {it} {name}: {d}");
                }
            }
        }
    }
    r.check("copy_order: routes are all Card", wrong_route == 0, format!("{wrong_route} other"));
    r.check("copy_order: 16 iterations, both reads see their own copy", bad == 0, if bad == 0 { "32 reads ok".into() } else { format!("{bad} wrong; {first}") });
    Ok(())
}

/// A 64-bit value the CPU stores between lists is what the next list reads.
fn value_later_list(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    for (name, card_written) in [("value_later_list", false), ("value_later_list_card_written", true)] {
        let at = watched(TILE)?;
        if card_written {
            card_writes(at as u64, TILE as u64);
        }
        let o = offset(at, TILE)?;
        cycle(gpu, |_| Ok(()))?;
        let (mut bad, mut first) = (0, String::new());
        for i in 0..100u64 {
            let place = (i % 2) as usize * 2 * 4096; // page 0 and page 2 of the tile
            let v = 0x0123_4567_89AB_0000u64 + i * 0x0001_0000_0001;
            // SAFETY: inside the watched allocation, 8-aligned.
            unsafe { ((at + place) as *mut u64).write_volatile(v) };
            let rd = Reader::new(gpu, card, 0, o + place as u64, 2)?;
            cycle(gpu, |l| {
                rd.record(gpu, prog, l);
                Ok(())
            })?;
            let got = rd.get(gpu)?;
            let seen = u64::from(got[0]) | u64::from(got[1]) << 32;
            if seen != v {
                bad += 1;
                if first.is_empty() {
                    first = format!("round {i}: read {seen:#x}, stored {v:#x}");
                }
            }
        }
        r.check(name, bad == 0, if bad == 0 { "100 values seen by the next list".into() } else { format!("{bad} of 100 stale; {first}") });
    }
    Ok(())
}

/// Two harvests done before either batch goes; the later batch is sent first and must bring both.
fn out_of_order(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    let at = watched(2 * TILE)?;
    let o = offset(at, 2 * TILE)?;
    cycle(gpu, |_| Ok(()))?;
    let wait = |e| {
        let start = Instant::now();
        while !harvested(e) {
            if start.elapsed() > Duration::from_secs(5) {
                return Err::<(), String>("harvest not done in 5 s".into());
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        Ok(())
    };
    put(at, 0xC1, 0, 16);
    let e1 = request_harvest();
    wait(e1)?;
    put(at, 0xC2, (TILE / 4) as u32, 16);
    let e2 = request_harvest();
    wait(e2)?;
    let h2 = take_harvest(e2).ok_or("second harvest not handed over")?;
    let h1 = take_harvest(e1).ok_or("first harvest not handed over")?;
    r.check("out_of_order: the earlier batch, taken later, brings nothing", h1.work.host.is_empty(), format!("{} lists", h1.work.host.len()));
    gpu.execute(&h2.work.host);
    let (a, b) = (Reader::new(gpu, card, 0, o, 16)?, Reader::new(gpu, card, 2, o + TILE as u64, 16)?);
    gpu.run(LIMIT, |l| {
        a.record(gpu, prog, l);
        b.record(gpu, prog, l);
        Ok(())
    })?;
    landed(e2);
    verify(r, "out_of_order: the first harvest's write", &a.get(gpu)?, &want(0xC1, 0, 16));
    verify(r, "out_of_order: the second harvest's write", &b.get(gpu)?, &want(0xC2, (TILE / 4) as u32, 16));
    Ok(())
}

/// Part of a watched allocation is decommitted (told first, as the OS layer does) after it was
/// written: the harvest must not fault, and the rest still goes up.
fn decommit(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    let at = watched(4 * TILE)?;
    let o = offset(at, 4 * TILE)?;
    cycle(gpu, |_| Ok(()))?;
    put(at, 0xD1, 0, 16);
    put(at, 0xD3, (2 * TILE / 4) as u32, 16);
    victory_gpu2::memory::title_memory_freed(at + 2 * TILE, 2 * TILE);
    // SAFETY: our allocation; its second half goes.
    let ok = unsafe { VirtualFree((at + 2 * TILE) as *mut _, 2 * TILE, MEM_DECOMMIT) }.is_ok();
    r.check("decommit: second half decommitted", ok, "");
    cycle(gpu, |_| Ok(()))?;
    verify(r, "decommit: the first half's write went up, no fault", &mirror(gpu, prog, card, o, 16)?, &want(0xD1, 0, 16));
    Ok(())
}

fn budget(r: &mut Report) {
    let (bytes, ns) = (total(Counter::PageCopyBytes), total(Counter::PageCopyNs));
    r.say(format!(
        "budget: PageCopyBytes {:.2} MB, PageCopyNs {:.2} ms, harvests {}",
        bytes as f64 / 1e6,
        ns as f64 / 1e6,
        CYCLES.load(Relaxed)
    ));
    r.check("budget: PageCopyBytes > 0", bytes > 0, format!("{bytes} bytes"));
    r.say(format!(
        "budget: sync copies {}, scatter records {} in {} dispatches, ScatterNs {:.2} ms, scatter_fallbacks {}",
        total(Counter::SyncCopies),
        total(Counter::ScatterRecords),
        total(Counter::ScatterWindows),
        total(Counter::ScatterNs) as f64 / 1e6,
        total(Counter::ScatterFallbacks)
    ));
}
