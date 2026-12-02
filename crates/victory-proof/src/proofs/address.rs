//! (M3) Title memory by address on the mirror: a translated program that loads and stores through
//! raw 40-bit addresses (`program::by_address`) finds its pages through a directory whose entries
//! are the new core's (`memory::by_address::entry`: the mirror's window and the offset in it),
//! reads them through the run of views the new core writes into every host view heap
//! (`memory::by_address::write_views`), notes the pages it found empty in the faults buffer, and has
//! its stores dropped on a closed page and on a page with no entry.
//!
//! The mirror here is a reserved buffer of two windows and a part of a third, with tiles bound at
//! both ends of each window. The core's window size decides the proof; 4 GiB (a shader's 32-bit
//! offset), 4 GiB less a tile, 2 and 1 GiB are tried for the record (M3: 4 GiB read zeros). Each case: what the program read or wrote, dword for dword.

use victory_shader::RootType;
use victory_shader::emit::{MEMORY_FAULTS, MEMORY_PAGES, MEMORY_READ_ONLY, SLOT_FAULTS, SLOT_MEMORY, USER_MEMORY_BASE};
use victory_gpu2::memory::by_address::{WINDOW, entry, run as run_len, write_views};

/// Window sizes tried for the record (the core's, [`WINDOW`], decides the proof).
const OTHERS: [u64; 4] = [4 << 30, (4 << 30) - (64 << 10), 2 << 30, 1 << 30];
use windows::Win32::Graphics::Direct3D12::*;

use super::{LIMIT, compare, copy_out, fill, pattern};
use crate::Report;
use crate::gpu::{Bind, Gpu, Program, R, TILE, err, transition};

/// The run's first slot, and the program's table (its address buffer, then its out buffer).
const BASE: u32 = 1000;
const TABLE: u32 = 2000;
/// Threads (one group).
const N: usize = 64;

pub fn run(gpu: &Gpu, _o: &super::Options) -> Report {
    let mut r = Report::new("address");
    if let Err(e) = body(gpu, &mut r, WINDOW, true) {
        r.check("ran", false, e);
    }
    for w in OTHERS {
        r.say(format!("record: windows of {w:#x} bytes"));
        if let Err(e) = body(gpu, &mut r, w, false) {
            r.say(format!("record: did not run: {e}"));
        }
    }
    r
}

/// The title page of mirror place `k`.
fn title_page(k: usize) -> u64 {
    0x5_0000 + 3 * k as u64
}
/// A page with no entry.
const EMPTY: u64 = 0x6_0000;
/// Dwords of a page each place is read at.
const AT: [u32; 8] = [0, 1, 100, 4095, 8000, 16383, 12345, 2];

fn address(page: u64, dword: u32) -> u64 {
    (page << 16) + u64::from(dword) * 4
}

/// A CPU-visible buffer the card writes (the new core's faults buffer), zeroed: it and its mapping.
fn shared(gpu: &Gpu, bytes: u64) -> R<(ID3D12Resource, *mut u32)> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    };
    let mut b: Option<ID3D12Resource> = None;
    let mut p = std::ptr::null_mut();
    // SAFETY: plain creation and mapping.
    unsafe {
        gpu.dev
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &crate::gpu::buffer_desc(bytes, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS),
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut b,
            )
            .map_err(err)?;
        let b = b.ok_or("no faults buffer")?;
        b.Map(0, None, Some(&mut p)).map_err(err)?;
        std::ptr::write_bytes(p.cast::<u8>(), 0, bytes as usize);
        Ok((b, p.cast()))
    }
}

/// Runs `prog` on the addresses in `pairs`, binding the directory, the faults and the run as
/// translation does (`bind.rs`): the dwords it stored in its out buffer.
fn dispatch(gpu: &Gpu, prog: &Program, pairs: &[u32], directory: u64, faults: u64) -> R<Vec<u32>> {
    let input = gpu.upload(pairs)?;
    gpu.raw_srv(TABLE, &input, 0, (pairs.len() * 4) as u64);
    let bytes = (N * 4) as u64;
    let out = gpu.card_buffer(256)?;
    gpu.raw_uav(TABLE + 1, &out, 0, bytes);
    let rb = gpu.readback(bytes)?;
    let s = &prog.shader;
    let mut ud = vec![0u32; s.user_data_dwords().max(1) as usize];
    for u in &s.user_data {
        ud[u.index as usize] = match u.root {
            RootType::Table => TABLE * 32,
            RootType::Other(k) if k == USER_MEMORY_BASE => BASE,
            other => return Err(format!("a user-data dword of kind {other:?}")),
        };
    }
    // Root views after the user data, by slot then kind (`Host::root_signature_for`).
    let mut views: Vec<(u8, u8)> = s.root_cbvs.iter().map(|&r| (r, 0)).chain(s.root_srvs.iter().map(|&r| (r, 1))).chain(s.root_uavs.iter().map(|&r| (r, 2))).collect();
    views.sort_unstable();
    views.dedup();
    gpu.run(LIMIT, |l| {
        // SAFETY: live objects; the constants are copied at record time.
        unsafe {
            l.SetDescriptorHeaps(&[Some(gpu.views.clone())]);
            l.SetComputeRootSignature(&prog.root);
            l.SetPipelineState(&prog.pso);
            l.SetComputeRoot32BitConstants(0, ud.len() as u32, ud.as_ptr().cast(), 0);
            for (i, &(slot, kind)) in views.iter().enumerate() {
                let param = 1 + i as u32;
                match (slot, kind) {
                    (SLOT_MEMORY, 1) => l.SetComputeRootShaderResourceView(param, directory),
                    (SLOT_FAULTS, 2) => l.SetComputeRootUnorderedAccessView(param, faults),
                    other => return Err(format!("a root view the proof does not bind: {other:?}")),
                }
            }
            l.Dispatch(1, 1, 1);
            l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            l.CopyBufferRegion(&rb, 0, &out, 0, bytes);
        }
        Ok(())
    })?;
    gpu.read(&rb, 0, N)
}

/// A check that decides the proof (`decisive`: the core's window size) or a line for the record.
fn check(r: &mut Report, decisive: bool, what: &str, ok: bool, detail: impl std::fmt::Display) {
    if decisive {
        r.check(what, ok, detail);
    } else {
        r.say(format!("record: {} {what}: {detail}", if ok { "ok  " } else { "FAIL" }));
    }
}

fn body(gpu: &Gpu, r: &mut Report, window: u64, decisive: bool) -> R<()> {
    let read = gpu.program(&crate::program::by_address(false))?;
    let store = gpu.program(&crate::program::by_address(true))?;

    // The mirror: two windows and a part of a third; tiles at both ends of each.
    let capacity = 2 * window + 4 * TILE;
    let windows = run_len(capacity, window) - 1;
    check(r, decisive, "windows", windows == 3, format!("{windows} windows of {window:#x} bytes, run of {}", windows + 1));
    let places = [TILE, window - TILE, window + 2 * TILE, 2 * window - TILE, 2 * window + TILE];
    let mirror = gpu.reserved(capacity)?;
    let heap = gpu.card_heap(places.len() as u64 * TILE)?;
    let binds: Vec<Bind> = places.iter().enumerate().map(|(i, &m)| Bind { at: (m / TILE) as u32, heap_tile: i as u32, count: 1 }).collect();
    gpu.map_tiles(&mirror, &heap, &binds);
    let page_words = (TILE / 4) as u32;
    let data = |k: usize| -> Vec<u32> { (0..page_words).map(|i| pattern(0x10 + k as u32, i)).collect() };
    for (k, &m) in places.iter().enumerate() {
        fill(gpu, &mirror, m, &data(k))?;
    }

    // The run, as the new core writes it into every host view heap.
    write_views(&gpu.dev, &mirror, capacity, window, |i| gpu.view_cpu(i), BASE);

    // The directory: place 1 closed, the rest open; EMPTY and the pages next to place 0 have none.
    let mut dir = vec![0u32; MEMORY_PAGES as usize * 2];
    for (k, &m) in places.iter().enumerate() {
        let e = entry(m, window, windows, k == 1).ok_or("no entry")?;
        let p = title_page(k) as usize;
        dir[2 * p] = e[0];
        dir[2 * p + 1] = e[1];
    }
    check(r, decisive, "a closed entry", dir[2 * title_page(1) as usize] & MEMORY_READ_ONLY != 0, format!("{:#x}", dir[2 * title_page(1) as usize]));
    let directory = gpu.upload(&dir)?;
    // SAFETY: plain query.
    let directory = unsafe { directory.GetGPUVirtualAddress() };
    let (faults, notes) = shared(gpu, u64::from(MEMORY_FAULTS) * 4)?;
    // SAFETY: plain query.
    let faults_va = unsafe { faults.GetGPUVirtualAddress() };
    let noted = || -> Vec<u64> {
        let mut v: Vec<u64> = (1..MEMORY_FAULTS as usize)
            // SAFETY: inside the mapping; the card has finished.
            .map(|i| u64::from(unsafe { notes.add(i).read_volatile() }))
            .filter(|&p| p != 0)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    let clear_notes = || {
        // SAFETY: inside the mapping; nothing runs.
        unsafe { std::ptr::write_bytes(notes, 0, MEMORY_FAULTS as usize) };
    };

    // Reads: 8 dwords of each place, 8 of a page with no entry, 8 of the page after place 0's.
    let mut pairs = Vec::new();
    let mut want = Vec::new();
    for k in 0..places.len() {
        for &j in &AT {
            let a = address(title_page(k), j);
            pairs.extend([a as u32, (a >> 32) as u32]);
            want.push(data(k)[j as usize]);
        }
    }
    for page in [EMPTY, title_page(0) + 1] {
        for &j in &AT {
            let a = address(page, j);
            pairs.extend([a as u32, (a >> 32) as u32]);
            want.push(0);
        }
    }
    // And the last eight threads: other dwords of place 3 (the end of window 1).
    for &j in &AT {
        let a = address(title_page(3), j ^ 7);
        pairs.extend([a as u32, (a >> 32) as u32]);
        want.push(data(3)[(j ^ 7) as usize]);
    }
    if want.len() != N {
        return Err(format!("{} cases for {N} threads", want.len()));
    }
    let got = dispatch(gpu, &read, &pairs, directory, faults_va)?;
    let (bad, what) = compare(&got[..40], &want[..40]);
    check(r, decisive, "reads through every window (offsets near their end, a part window)", bad == 0, what);
    for k in 0..places.len() {
        let (bad, what) = compare(&got[8 * k..8 * k + 8], &want[8 * k..8 * k + 8]);
        r.say(format!("  place {k} (mirror {:#x}): {} {what}", places[k], if bad == 0 { "ok" } else { "WRONG" }));
    }
    let (bad, what) = compare(&got[40..56], &want[40..56]);
    check(r, decisive, "a page with no entry reads 0", bad == 0, what);
    let (bad, what) = compare(&got[56..], &want[56..]);
    check(r, decisive, "other dwords of the page at the end of window 1", bad == 0, what);
    let faulted = noted();
    let want_faults = vec![title_page(0) + 1, EMPTY];
    check(r, decisive, "the pages with no entry are noted, and only they", faulted == want_faults, format!("{faulted:#x?}"));

    // Stores: places 2 and 4 open, place 1 closed, a page with no entry.
    clear_notes();
    let mut pairs = Vec::new();
    for k in [2usize, 4, 1] {
        for &j in &AT {
            let a = address(title_page(k), j);
            pairs.extend([a as u32, (a >> 32) as u32]);
        }
    }
    while pairs.len() < 2 * N {
        let a = address(EMPTY, (pairs.len() / 2) as u32);
        pairs.extend([a as u32, (a >> 32) as u32]);
    }
    let got = dispatch(gpu, &store, &pairs, directory, faults_va)?;
    let ran: Vec<u32> = (0..N as u32).map(|i| i + 0xA000).collect();
    let (bad, what) = compare(&got, &ran);
    check(r, decisive, "the store program ran", bad == 0, what);
    for (n, (k, open)) in [(2usize, true), (4, true), (1, false)].into_iter().enumerate() {
        let now = copy_out(gpu, &mirror, places[k], page_words as usize)?;
        let mut want = data(k);
        if open {
            for (i, &j) in AT.iter().enumerate() {
                want[j as usize] = (8 * n + i) as u32 + 0xA000;
            }
        }
        let (bad, what) = compare(&now, &want);
        let name = if open { format!("stores land on open place {k} (window {})", places[k] / window) } else { format!("stores on closed place {k} are dropped") };
        check(r, decisive, &name, bad == 0, what);
    }
    let faulted = noted();
    check(r, decisive, "stores to a page with no entry are dropped and noted", faulted == vec![EMPTY], format!("{faulted:#x?}"));
    // The page next to the stored ones is untouched.
    let next = copy_out(gpu, &mirror, places[0], page_words as usize)?;
    let (bad, what) = compare(&next, &data(0));
    check(r, decisive, "other pages untouched", bad == 0, what);
    Ok(())
}
