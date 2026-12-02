//! The memory spine (`victory-gpu2::memory`) on the real host stack: synthetic title memory (watched
//! allocations and section views), told to the spine as the OS layer would tell it, harvested in
//! "batches" (`cycle`), and read back from the mirror. No title data.
//!
//! Tests: `alias`, `remap`, `mixed_page`, `same_value_rewrite`, `copy_order`, `value_later_list`,
//! `out_of_order`, `decommit`, `budget`.
//!
//! **Merge mode** (on by default with `VICTORY_COMPARE=1`, off with `VICTORY_MERGE=0`;
//! `victory-gpu2::memory::harvest::merge`):
//! card tiles with a slot of the reference keep no "last sent"; their dirty parts go up whole and are
//! merged on the card against the slot (the base), and card results come back as pairs (new, old). The
//! proof says whether it ran, and then runs one case a sequence of the protocol on the real card
//! (`merge_*`): a title store while a card write is in flight, the old value stored after the landing,
//! a landing between a harvest's copy and its list, a block the card writes twice, a piece behind a
//! later sync list, a find that overflows, a card-side copy into a base tile, a sealed tile and its
//! fetch (with `VICTORY_SEAL=1`), and a tile with no slot (with `VICTORY_REF_MB=64`: 1,024 slots).
//! With `VICTORY_MERGE_AUDIT=1` the audit runs at every harvest and `merge_audit` checks it on tiles
//! of its own. The audit's lines about other tiles in that run are right and expected: `mixed_page`
//! and `copy_order` write the mirror in lists whose ranges they never hand over, which is what the
//! audit is there to find.
//! `same_value_rewrite` is left out in merge mode: it lands a whole entry against "last sent", which a
//! base tile does not keep (`harvest_readback` is the same case through the find).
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
    // Merge mode: asked for and running, or neither.
    r.say(format!("info merge mode: {} (VICTORY_MERGE={})", if card.merges() { "on" } else { "off" }, std::env::var("VICTORY_MERGE").unwrap_or_else(|_| "(not set)".into())));
    // (On by default wherever the compare runs; `VICTORY_MERGE=0` turns it off.)
    let want = Card::merge_asked() && Card::compare_asked();
    r.check("mode: merge mode runs with the compare unless VICTORY_MERGE=0, and only then", card.merges() == want, format!("merges {}, want {want}", card.merges()));
    for (name, f) in tests {
        if card.merges() && name == "same_value_rewrite" {
            r.say("info same_value_rewrite: left out in merge mode (a whole entry lands against \"last sent\"; harvest_readback is the case through the find)".to_string());
            continue;
        }
        let (records, merged) = (total(Counter::ScatterRecords), total(Counter::MergeBytes));
        if let Err(e) = f(gpu, &prog, card, &mut r) {
            r.check(name, false, e);
        }
        // The cases with title stores to card-written tiles (`copy_order` has none: its card tiles
        // are written by card-side copies only).
        if card.sync_mode() != "copies" && matches!(name, "mixed_page" | "same_value_rewrite" | "value_later_list") {
            if card.merges() {
                let n = total(Counter::MergeBytes) - merged;
                r.check(&format!("{name}: its title stores went through the merge"), n > 0, format!("{n} bytes"));
            } else {
                let n = total(Counter::ScatterRecords) - records;
                r.check(&format!("{name}: its title stores went through the scatter pass"), n > 0, format!("{n} records"));
            }
        }
        if let Some(e) = gpu.removed() {
            r.check(name, false, format!("device removed: {e}"));
            return r;
        }
    }
    if card.merges() {
        let merges: [(&str, fn(&Gpu, &Program, &Card, &mut Report) -> R<()>); 12] = [
            ("merge_store_in_flight", merge_store_in_flight),
            ("merge_old_value", merge_old_value),
            ("merge_landing_between", merge_landing_between),
            ("merge_written_twice", merge_written_twice),
            ("merge_behind_a_later_list", merge_behind_a_later_list),
            ("merge_pair_again", merge_pair_again),
            ("merge_put_back", merge_put_back),
            ("merge_overflow", merge_overflow),
            ("merge_card_copy", merge_card_copy),
            ("merge_seal_fetch", merge_seal_fetch),
            ("merge_no_slot", merge_no_slot),
            ("merge_audit", merge_audit),
        ];
        for (name, f) in merges {
            if let Err(e) = f(gpu, &prog, card, &mut r) {
                r.check(name, false, e);
            }
            if let Some(e) = gpu.removed() {
                r.check(name, false, format!("device removed: {e}"));
                return r;
            }
        }
        r.say(format!(
            "budget (merge): merged {:.2} MB of parts on {} tile visits in {:.2} ms; {} ack records in {:.2} ms; found pairs {:.3} MB; compare {:.2} ms; kept bytes {}; refound blocks {}; visits with no slot {}",
            total(Counter::MergeBytes) as f64 / 1e6,
            total(Counter::MergeTiles),
            total(Counter::MergeNs) as f64 / 1e6,
            total(Counter::AckRecords),
            total(Counter::AckNs) as f64 / 1e6,
            total(Counter::FoundPairBytes) as f64 / 1e6,
            total(Counter::CompareNs) as f64 / 1e6,
            total(Counter::MergeKeptBytes),
            total(Counter::MergeRefound),
            total(Counter::MergeNoSlotVisits),
        ));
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
        // (Merge mode: no readback of its own; the result comes back with the harvest's find.)
        wrong_route += routes.iter().filter(|x| if card.merges() { !matches!(x, CopyRoute::Carried) } else { !matches!(x, CopyRoute::Card(_)) }).count();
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
    r.check(if card.merges() { "copy_order: routes are all Carried (merge mode)" } else { "copy_order: routes are all Card" }, wrong_route == 0, format!("{wrong_route} other"));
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

// ---- Merge mode: one case a sequence (`victory-gpu2::memory::harvest::merge`) ----

/// A batch taken and sent whose landings are still to come: its harvest's card work (the find first,
/// then its sync list) ran, then the test's list.
struct Sent {
    e: HarvestEpoch,
    h: victory_gpu2::memory::Harvest,
}

/// Waits for harvest `e`.
fn wait_harvest(e: HarvestEpoch) -> R<()> {
    let start = Instant::now();
    while !harvested(e) {
        if start.elapsed() > Duration::from_secs(5) {
            return Err("harvest not done in 5 s".into());
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    CYCLES.fetch_add(1, Relaxed);
    Ok(())
}

/// Takes harvest `e` (done), sends its card work and then the test's list, and waits for the card.
fn send_taken(gpu: &Gpu, e: HarvestEpoch, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R<()>) -> R<Sent> {
    let h = take_harvest(e).ok_or("harvest not handed over")?;
    gpu.execute(&h.work.host);
    gpu.run(LIMIT, f)?;
    Ok(Sent { e, h })
}

/// A harvest, then [`send_taken`].
fn send(gpu: &Gpu, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R<()>) -> R<Sent> {
    let e = request_harvest();
    wait_harvest(e)?;
    send_taken(gpu, e, f)
}

impl Sent {
    /// The batch's landing, as the line does it: its harvest's entries with their `through`, then
    /// `landed`, then the entries go. How many entries landed.
    fn land(self) -> usize {
        for &(i, through) in &self.h.readbacks {
            readback::land(i, through);
        }
        landed(self.e);
        for &(i, _) in &self.h.readbacks {
            readback_done(i);
        }
        self.h.readbacks.len()
    }
}

/// Dword `i` of title memory at `at`.
fn peek(at: usize, i: u32) -> u32 {
    // SAFETY: inside memory the test made.
    unsafe { ((at + 4 * i as usize) as *const u32).read_volatile() }
}

fn poke(at: usize, i: u32, v: u32) {
    // SAFETY: inside memory the test made.
    unsafe { ((at + 4 * i as usize) as *mut u32).write_volatile(v) };
}

/// Card-written tiles of pattern `tag`, their bases filled, that the title has stored to since (so the
/// labels leave them shared for the next 300 harvests: their card results come back through the find,
/// not by a fetch): their address.
fn base_tile(gpu: &Gpu, tag: u32, tiles: usize) -> R<usize> {
    let at = card_only_tile(gpu, tag, tiles)?;
    for k in 0..tiles {
        // (A store of the value it holds: write watching sees it, nothing changes.)
        let i = (k * TILE / 4) as u32 + 7;
        poke(at, i, peek(at, i));
    }
    cycle(gpu, |_| Ok(()))?;
    Ok(at)
}

/// Card-written tiles of pattern `tag`, their bases filled, that the title has not touched since.
fn card_only_tile(gpu: &Gpu, tag: u32, tiles: usize) -> R<usize> {
    let at = watched(tiles * TILE)?;
    put(at, tag, 0, (tiles * TILE / 4) as u32);
    cycle(gpu, |_| Ok(()))?;
    card_writes(at as u64, (tiles * TILE) as u64);
    // The whole send: the list fills the tiles' slots (their bases).
    cycle(gpu, |_| Ok(()))?;
    Ok(at)
}

/// Runs `f` and says how many blocks the finds took and how many sealed tiles were fetched meanwhile (a
/// case that is about the find must see blocks and no fetch).
fn found_and_fetched<T>(f: impl FnOnce() -> R<T>) -> R<(T, u64, u64)> {
    let (found, fetches) = (total(Counter::CompareBlocksFound), total(Counter::Fetches));
    let out = f()?;
    Ok((out, total(Counter::CompareBlocksFound) - found, total(Counter::Fetches) - fetches))
}

/// The card stores `values` at dwords `first..` of the tile at `at` (the mirror only), in a batch of
/// its own, and the batch's written range is handed over as the line does at its send.
fn card_stores(gpu: &Gpu, card: &Card, at: usize, tiles: usize, stores: &[(u32, &[u32])]) -> R<()> {
    let o = offset(at, tiles * TILE)?;
    let ups: Vec<_> = stores.iter().map(|(_, v)| gpu.upload(v)).collect::<R<Vec<_>>>()?;
    gpu.run(LIMIT, |l| {
        for ((first, v), up) in stores.iter().zip(&ups) {
            // SAFETY: live resources, in range (from common-state buffers: promoted).
            unsafe { l.CopyBufferRegion(card.mirror(), o + 4 * u64::from(*first), up, 0, 4 * v.len() as u64) };
        }
        Ok(())
    })?;
    narrow::handed([std::sync::Arc::new(vec![(at as u64, (tiles * TILE) as u64)])]);
    Ok(())
}

/// What the next list reads of dwords `first..first + n` of the tile at `at` (a batch of its own).
fn card_reads(gpu: &Gpu, prog: &Program, card: &Card, at: usize, first: u32, n: u32) -> R<Vec<u32>> {
    let rd = Reader::new(gpu, card, 0, offset(at, TILE)? + 4 * u64::from(first), n)?;
    cycle(gpu, |l| {
        rd.record(gpu, prog, l);
        Ok(())
    })?;
    rd.get(gpu)
}

/// Sequence 1: a title store while a card write to the same dword is in flight. The title's value
/// stays in title memory and wins on the card; the card's other dwords land.
fn merge_store_in_flight(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    let at = base_tile(gpu, 0x51, 1)?;
    let kept0 = total(Counter::MergeKeptBytes);
    card_stores(gpu, card, at, 1, &[(8, &[0xC0C0_0001, 0xC0C0_0002, 0xC0C0_0003, 0xC0C0_0004])])?;
    poke(at, 9, 0x7171_7171);
    let entries = cycle_readbacks(gpu, |_| Ok(()))?;
    // (The tile was forced: its acks and the kept dword go up.)
    cycle(gpu, |_| Ok(()))?;
    let want = [0xC0C0_0001, 0x7171_7171, 0xC0C0_0003, 0xC0C0_0004];
    let title: Vec<u32> = (8..12).map(|i| peek(at, i)).collect();
    let got = card_reads(gpu, prog, card, at, 8, 4)?;
    r.check(
        "merge_store_in_flight: the title's store stays and wins on the card; the card's other dwords land",
        title == want && got == want && entries > 0 && total(Counter::MergeKeptBytes) > kept0,
        format!("title {title:x?} mirror {got:x?} (want {want:x?}); kept bytes {}", total(Counter::MergeKeptBytes) - kept0),
    );
    Ok(())
}

/// Sequence 2: after a card result landed, a title store of the value the dword held before goes up
/// (the ack told the base the card's value), in the visit that takes the ack and in a later one.
fn merge_old_value(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    let at = base_tile(gpu, 0x52, 1)?;
    let old = pattern(0x52, 40);
    let mut bad = Vec::new();
    let (found0, fetches0) = (total(Counter::CompareBlocksFound), total(Counter::Fetches));
    for (round, ack_first) in [false, true, false, true].into_iter().enumerate() {
        let v = 0xD000_0000 | round as u32;
        card_stores(gpu, card, at, 1, &[(40, &[v])])?;
        cycle_readbacks(gpu, |_| Ok(()))?;
        if peek(at, 40) != v {
            bad.push(format!("round {round}: the card's value did not land ({:#x})", peek(at, 40)));
        }
        if ack_first {
            cycle(gpu, |_| Ok(()))?;
        }
        poke(at, 40, old);
        let got = card_reads(gpu, prog, card, at, 40, 1)?;
        if got != [old] {
            bad.push(format!("round {round} (ack first {ack_first}): the next list read {:#x}, the title stored {old:#x}", got[0]));
        }
    }
    let (found, fetches) = (total(Counter::CompareBlocksFound) - found0, total(Counter::Fetches) - fetches0);
    r.check("merge_old_value: a store of the old value after the landing reaches the card", bad.is_empty() && found == 4 && fetches == 0, format!("{} ({found} blocks found, {fetches} fetches)", bad.join("; ")));
    Ok(())
}

/// Sequence 3: a landing between a harvest's copy of the part and that harvest's list. The list sends
/// nothing over the card's bytes; the ack goes with the next visit (shown by the old value then
/// reaching the card).
fn merge_landing_between(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    let at = base_tile(gpu, 0x53, 1)?;
    let old = pattern(0x53, 100);
    let (found0, fetches0) = (total(Counter::CompareBlocksFound), total(Counter::Fetches));
    card_stores(gpu, card, at, 1, &[(100, &[0xE000_0001])])?;
    let found = send(gpu, |_| Ok(()))?;
    // The title dirties the part; the next harvest reads it (the dword still holds the old value).
    poke(at, 120, 0x1212_1212);
    let e = request_harvest();
    wait_harvest(e)?;
    // The landing, after that harvest's copy and before its list.
    found.land();
    let landed_value = peek(at, 100);
    let rd = Reader::new(gpu, card, 0, offset(at, TILE)? + 400, 21)?;
    let late = send_taken(gpu, e, |l| {
        rd.record(gpu, prog, l);
        Ok(())
    })?;
    let got = rd.get(gpu)?;
    late.land();
    r.check(
        "merge_landing_between: the list sent nothing over the card's dword, and brought the title's",
        landed_value == 0xE000_0001 && got[0] == 0xE000_0001 && got[20] == 0x1212_1212 && total(Counter::CompareBlocksFound) - found0 == 1 && total(Counter::Fetches) == fetches0,
        format!("title {landed_value:#x}, the list read {:#x} and {:#x}; {} blocks found, {} fetches", got[0], got[20], total(Counter::CompareBlocksFound) - found0, total(Counter::Fetches) - fetches0),
    );
    // The ack rides the next visit; then the old value differs from the base and goes up.
    cycle(gpu, |_| Ok(()))?;
    poke(at, 100, old);
    let got = card_reads(gpu, prog, card, at, 100, 1)?;
    r.check("merge_landing_between: the ack reached the base with the next visit", got == [old], format!("the next list read {:#x} (the title stored {old:#x})", got[0]));
    Ok(())
}

/// Sequence 4: a block the card writes twice, found the second time before the first landing's ack
/// reached the card. Both results land.
fn merge_written_twice(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    let at = base_tile(gpu, 0x54, 1)?;
    let old = pattern(0x54, 200);
    let (found0, fetches0) = (total(Counter::CompareBlocksFound), total(Counter::Fetches));
    card_stores(gpu, card, at, 1, &[(200, &[0xF000_0001])])?;
    let first = send(gpu, |_| Ok(()))?;
    // The card writes the dword again, and another of the same block.
    card_stores(gpu, card, at, 1, &[(200, &[0xF000_0002]), (210, &[0xF000_0003])])?;
    first.land();
    let after_first = peek(at, 200);
    // The second find runs before the first landing's ack (which rides this harvest's own list).
    cycle_readbacks(gpu, |_| Ok(()))?;
    let title = (peek(at, 200), peek(at, 210));
    r.check(
        "merge_written_twice: both results land (the second against what the first stored)",
        after_first == 0xF000_0001 && title == (0xF000_0002, 0xF000_0003) && total(Counter::CompareBlocksFound) - found0 == 2 && total(Counter::Fetches) == fetches0,
        format!("after the first landing {after_first:#x}; then {:#x} {:#x}; {} blocks found, {} fetches", title.0, title.1, total(Counter::CompareBlocksFound) - found0, total(Counter::Fetches) - fetches0),
    );
    cycle(gpu, |_| Ok(()))?;
    poke(at, 200, old);
    let got = card_reads(gpu, prog, card, at, 200, 11)?;
    r.check("merge_written_twice: the base follows (the old value then goes up)", got[0] == old && got[10] == 0xF000_0003, format!("{:#x} {:#x}", got[0], got[10]));
    Ok(())
}

/// Sequence 5: a piece that runs behind a sync list carrying a title store to the dword it writes.
/// The find reports the card's value against the title's, and it lands.
fn merge_behind_a_later_list(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    let at = base_tile(gpu, 0x55, 1)?;
    poke(at, 300, 0x3434_3434);
    cycle(gpu, |_| Ok(()))?;
    let (_, found, fetches) = found_and_fetched(|| {
        card_stores(gpu, card, at, 1, &[(300, &[0xA5A5_0001])])?;
        cycle_readbacks(gpu, |_| Ok(()))
    })?;
    let title = peek(at, 300);
    let got = card_reads(gpu, prog, card, at, 300, 1)?;
    r.check(
        "merge_behind_a_later_list: the card's later value lands over the title's earlier store",
        title == 0xA5A5_0001 && got == [0xA5A5_0001] && found == 1 && fetches == 0,
        format!("title {title:#x} mirror {:#x}; {found} blocks found, {fetches} fetches", got[0]),
    );
    Ok(())
}

/// Sequence 7: a find that finds more blocks than its out buffer takes. The rest is found by the next
/// find (the ranges are carried), the blocks taken once.
fn merge_overflow(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    const BLOCKS: u32 = 300;
    let at = base_tile(gpu, 0x56, 2)?;
    let (found0, over0) = (total(Counter::CompareBlocksFound), total(Counter::CompareOverflows));
    // One dword in each of 300 blocks of 256 bytes (64 dwords).
    let values: Vec<u32> = (0..BLOCKS).map(|k| 0xB000_0000 | k).collect();
    let stores: Vec<(u32, &[u32])> = (0..BLOCKS).map(|k| (k * 64 + 3, std::slice::from_ref(&values[k as usize]))).collect();
    card_stores(gpu, card, at, 2, &stores)?;
    for _ in 0..4 {
        cycle_readbacks(gpu, |_| Ok(()))?;
    }
    let bad = (0..BLOCKS).filter(|&k| peek(at, k * 64 + 3) != 0xB000_0000 | k).count();
    let (found, over) = (total(Counter::CompareBlocksFound) - found0, total(Counter::CompareOverflows) - over0);
    r.check(
        "merge_overflow: every block lands, each taken once, the first find having overflowed",
        bad == 0 && found == u64::from(BLOCKS) && over >= 1,
        format!("{bad} of {BLOCKS} blocks not landed; {found} blocks taken, {over} overflows"),
    );
    let got = card_reads(gpu, prog, card, at, 3, 1)?;
    r.check("merge_overflow: the mirror keeps the card's values", got == [0xB000_0000], format!("{:#x}", got[0]));
    Ok(())
}

/// Sequence 8: a card-side title copy into tiles with a base (`Card::record_copy`: mirror to mirror).
/// Its destination comes back with the harvest's find and lands.
fn merge_card_copy(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    const DW: u32 = (TILE / 4) as u32;
    let at = base_tile(gpu, 0x57, 2)?;
    let (src, dst) = (at as u64, (at + TILE) as u64);
    put(at, 0x99, 0, DW);
    let mut route = None;
    cycle(gpu, |l| {
        route = Some(card.record_copy(l, dst + 4096, src + 4096, 8192)?);
        Ok(())
    })?;
    // (The translation adds every card-route copy's destination to its piece's written ranges.)
    narrow::handed([std::sync::Arc::new(vec![(dst + 4096, 8192)])]);
    let (_, found, fetches) = found_and_fetched(|| cycle_readbacks(gpu, |_| Ok(())))?;
    let bad = (1024..3072).filter(|&i| peek(at + TILE, i) != pattern(0x99, i)).count();
    let outside = peek(at + TILE, 1023) == pattern(0x57, DW + 1023) && peek(at + TILE, 3072) == pattern(0x57, DW + 3072);
    r.check(
        "merge_card_copy: the copy's destination reaches title memory through the find",
        bad == 0 && outside && matches!(route, Some(CopyRoute::Carried)) && found == 32 && fetches == 0,
        format!("{bad} of 2048 dwords wrong; outside untouched {outside}; route {route:?}; {found} blocks found (want 32), {fetches} fetches"),
    );
    let got = card_reads(gpu, prog, card, at + TILE, 1024, 4)?;
    r.check("merge_card_copy: and stays in the mirror", got == want(0x99, 1024, 4), format!("{got:x?}"));
    Ok(())
}

/// Sequence 9: a card-only tile is sealed (no readback, no compare); the title's first touch fetches
/// it: every card byte reaches title memory, and the base follows (a store of an old value goes up).
/// Runs with `VICTORY_SEAL=1`.
fn merge_seal_fetch(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    if !victory_gpu2::memory::labels_on() {
        r.say("info merge_seal_fetch: not run (VICTORY_SEAL is not 1)".to_string());
        return Ok(());
    }
    let at = card_only_tile(gpu, 0x58, 1)?;
    let old = pattern(0x58, 500);
    let sealed0 = victory_gpu2::memory::sealed_tiles();
    // Batches hand the tile's range: the labels seal it at once (the title has not stored to it since
    // its base was filled; a tile it stored to would wait 300 harvests).
    let mut rounds = 0;
    while victory_gpu2::memory::sealed_tiles() == sealed0 && rounds < 500 {
        narrow::handed([std::sync::Arc::new(vec![(at as u64, TILE as u64)])]);
        cycle_readbacks(gpu, |_| Ok(()))?;
        rounds += 1;
    }
    let sealed = victory_gpu2::memory::sealed_tiles() > sealed0;
    r.check("merge_seal_fetch: a card-only base tile is sealed", sealed, format!("after {rounds} batches"));
    if !sealed {
        return Ok(());
    }
    // Card writes while it is sealed: nothing is read back.
    let (fetches0, found0) = (total(Counter::Fetches), total(Counter::CompareBlocksFound));
    card_stores(gpu, card, at, 1, &[(500, &[0x5EA1_FFFF]), (9000, &[0x5EA1_EEEE])])?;
    cycle_readbacks(gpu, |_| Ok(()))?;
    let found = total(Counter::CompareBlocksFound) - found0;
    // The title's first touch: a fault, a fetch.
    let (a, b) = (peek(at, 500), peek(at, 9000));
    let fetched = total(Counter::Fetches) - fetches0;
    r.check(
        "merge_seal_fetch: the first touch fetches the card's bytes; nothing was found while it was sealed",
        (a, b) == (0x5EA1_FFFF, 0x5EA1_EEEE) && fetched == 1 && found == 0,
        format!("read {a:#x} {b:#x}; {fetched} fetches; {found} blocks found while sealed"),
    );
    // The base took the card's bytes with the fetch: the old value differs from it and goes up.
    poke(at, 500, old);
    let got = card_reads(gpu, prog, card, at, 500, 1)?;
    r.check("merge_seal_fetch: a store of the old value after the fetch reaches the card", got == [old], format!("{:#x} (stored {old:#x})", got[0]));
    Ok(())
}

/// Sequence 6: a tile with no base slot keeps today's path. Runs when the reference is small enough to
/// fill here (`VICTORY_REF_MB=64`: 1,024 slots): 1,100 card tiles are filled, so the last have none.
fn merge_no_slot(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    let Some((used, slots, _)) = victory_gpu2::memory::compare_state() else { return Ok(()) };
    if slots > 1024 {
        r.say(format!("info merge_no_slot: not run (the reference has {slots} slots; VICTORY_REF_MB=64 gives 1,024)"));
        return Ok(());
    }
    let tiles = (slots - used) as usize + 8;
    let at = card_only_tile(gpu, 0x59, tiles)?;
    let Some((used, _, no_room)) = victory_gpu2::memory::compare_state() else { return Ok(()) };
    r.check("merge_no_slot: the reference is full and tiles went without a slot", used == slots && no_room > 0, format!("{used}/{slots} slots, {no_room} whole sends with no room"));
    // The last tile has no slot (slots go out in address order within a harvest).
    let t = at + (tiles - 1) * TILE;
    let visits0 = total(Counter::MergeNoSlotVisits);
    let o = offset(t, TILE)?;
    let up = gpu.upload(&want(0xCA, 256, 256))?;
    gpu.run(LIMIT, |l| {
        // SAFETY: live resources, in range.
        unsafe { l.CopyBufferRegion(card.mirror(), o + 1024, &up, 0, 1024) };
        Ok(())
    })?;
    // (The title's store first: the labels then leave the tile shared.)
    put(t, 0xBA, 0, 128);
    narrow::handed([std::sync::Arc::new(vec![(t as u64, TILE as u64)])]);
    cycle_readbacks(gpu, |_| Ok(()))?;
    cycle(gpu, |_| Ok(()))?;
    let title_ok = (256..512).all(|i| peek(t, i) == pattern(0xCA, i)) && (0..128).all(|i| peek(t, i) == pattern(0xBA, i));
    let got = card_reads(gpu, prog, card, t, 0, 512)?;
    let mut expect = want(0x59, ((tiles - 1) * TILE / 4) as u32, 512);
    expect[..128].copy_from_slice(&want(0xBA, 0, 128));
    expect[256..512].copy_from_slice(&want(0xCA, 256, 256));
    let (bad, detail) = compare(&got, &expect);
    let visits = total(Counter::MergeNoSlotVisits) - visits0;
    r.check(
        "merge_no_slot: a tile with no slot keeps both sides' bytes on today's path",
        title_ok && bad == 0 && visits > 0,
        format!("title memory ok {title_ok}; mirror: {detail}; {visits} visits on today's path"),
    );
    Ok(())
}

/// The audit (`VICTORY_MERGE_AUDIT=1`) on tiles of its own: one at rest (audited, nothing off), one
/// after a card result landed and was acked (the same), one with a card write nothing handed over (the
/// mirror is off the base: reported), one the title stores to at every batch (never audited).
fn merge_audit(gpu: &Gpu, _prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    if !std::env::var("VICTORY_MERGE_AUDIT").is_ok_and(|v| v.trim() == "1") {
        r.say("info merge_audit: not run (VICTORY_MERGE_AUDIT is not 1)".to_string());
        return Ok(());
    }
    // Four tiles of four allocations (each its own tile of the audit's walk), and a fifth whose range
    // is handed at every batch so that every harvest records a readback list.
    let (rest, landed_t, undeclared, busy, handed) = (base_tile(gpu, 0x61, 1)?, base_tile(gpu, 0x62, 1)?, base_tile(gpu, 0x63, 1)?, base_tile(gpu, 0x64, 1)?, base_tile(gpu, 0x65, 1)?);
    card_stores(gpu, card, landed_t, 1, &[(77, &[0xAD17_0001])])?;
    cycle_readbacks(gpu, |_| Ok(()))?;
    // A card write whose range is never handed over.
    let o = offset(undeclared, TILE)?;
    let up = gpu.upload(&[0xBAD0_BAD0u32])?;
    gpu.run(LIMIT, |l| {
        // SAFETY: live resources, in range.
        unsafe { l.CopyBufferRegion(card.mirror(), o + 400, &up, 0, 4) };
        Ok(())
    })?;
    let of = |at: usize| victory_gpu2::memory::audit_of(at as u64).unwrap_or((0, 0));
    let mut rounds = 0;
    while rounds < 400 && (of(rest).0 == 0 || of(landed_t).0 == 0 || of(undeclared).1 == 0) {
        poke(busy, 5, rounds);
        narrow::handed([std::sync::Arc::new(vec![(handed as u64, TILE as u64)])]);
        cycle_readbacks(gpu, |_| Ok(()))?;
        rounds += 1;
    }
    let (a, b, c, d) = (of(rest), of(landed_t), of(undeclared), of(busy));
    r.check(
        "merge_audit: tiles at rest are audited with nothing off; an undeclared card write is reported; a tile the title keeps storing to is never audited",
        a.0 > 0 && a.1 == 0 && b.0 > 0 && b.1 == 0 && c.1 > 0 && d == (0, 0),
        format!("(audits clean, audits off): at rest {a:?}, landed and acked {b:?}, undeclared write {c:?}, stored to at every batch {d:?}; {rounds} batches"),
    );
    Ok(())
}

/// A pair that comes again (review): the card sets a flag, it lands and is acked, the title clears it, the
/// card sets it again. Mirror block and base block are then byte for byte what the find copied out the
/// first time; the ack took the block's mark back, so it is found and lands every round.
fn merge_pair_again(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    const ROUNDS: u32 = 4;
    let at = base_tile(gpu, 0x5A, 1)?;
    let clear = pattern(0x5A, 600);
    let (found0, fetches0) = (total(Counter::CompareBlocksFound), total(Counter::Fetches));
    let mut bad = Vec::new();
    for round in 0..ROUNDS {
        card_stores(gpu, card, at, 1, &[(600, &[0xF1A6_F1A6])])?;
        cycle_readbacks(gpu, |_| Ok(()))?;
        if peek(at, 600) != 0xF1A6_F1A6 {
            bad.push(format!("round {round}: the flag did not land ({:#x})", peek(at, 600)));
        }
        // The ack, then the title's clear.
        cycle(gpu, |_| Ok(()))?;
        poke(at, 600, clear);
        let got = card_reads(gpu, prog, card, at, 600, 1)?;
        if got != [clear] {
            bad.push(format!("round {round}: the clear did not reach the card ({:#x})", got[0]));
        }
    }
    let (found, fetches) = (total(Counter::CompareBlocksFound) - found0, total(Counter::Fetches) - fetches0);
    r.check(
        "merge_pair_again: the same pair is found and lands every time it comes again",
        bad.is_empty() && found == u64::from(ROUNDS) && fetches == 0,
        format!("{} ({found} blocks found, want {ROUNDS}; {fetches} fetches)", bad.join("; ")),
    );
    Ok(())
}

/// The card writes a value, and writes the old value back before the first write's ack has reached the
/// card (found by the audit in a house run): mirror and base are equal again while title memory holds the
/// first value. The second write's find copies the equal pair, and it lands.
fn merge_put_back(gpu: &Gpu, prog: &Program, card: &Card, r: &mut Report) -> R<()> {
    let at = base_tile(gpu, 0x5B, 1)?;
    let old = pattern(0x5B, 700);
    let (found0, fetches0) = (total(Counter::CompareBlocksFound), total(Counter::Fetches));
    card_stores(gpu, card, at, 1, &[(700, &[0xABCD_0001])])?;
    let first = send(gpu, |_| Ok(()))?;
    // The card puts the old value back (its range handed over, as any piece's).
    card_stores(gpu, card, at, 1, &[(700, &[old])])?;
    first.land();
    let after_first = peek(at, 700);
    // The second write's find runs before the first landing's ack (which rides this harvest's own list).
    cycle_readbacks(gpu, |_| Ok(()))?;
    let after_second = peek(at, 700);
    cycle(gpu, |_| Ok(()))?;
    let got = card_reads(gpu, prog, card, at, 700, 1)?;
    let (found, fetches) = (total(Counter::CompareBlocksFound) - found0, total(Counter::Fetches) - fetches0);
    r.check(
        "merge_put_back: a card write that puts the old value back before the ack lands too",
        after_first == 0xABCD_0001 && after_second == old && got == [old] && found == 2 && fetches == 0,
        format!("title after the first landing {after_first:#x}, after the second {after_second:#x} (the old value {old:#x}); the next list read {:#x}; {found} blocks found (want 2), {fetches} fetches", got[0]),
    );
    Ok(())
}
