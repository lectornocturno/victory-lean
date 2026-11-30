//! (b) Constants: the title's constant buffers as raw views at the title's own 16-byte-aligned
//! offsets, read by a translated shader's scalar buffer loads (the translation reads an SRV-kind
//! descriptor with raw loads). For the record: a constant-buffer view at +16, which D3D12 forbids
//! (256-byte rule) and the stack may or may not honour.
//!
//! Each case reads bytes 0..32 and the dword at byte 36 of the view (`program::constants`).

use victory_shader::native::ResourceType;

use super::{compare, fill, pattern, probe};
use crate::Report;
use crate::gpu::{Bind, Gpu, Program, TILE};
use crate::program::{CONSTANT_DWORDS, constants};

pub fn run(gpu: &Gpu, _o: &super::Options) -> Report {
    let mut r = Report::new("constants");
    for (copied, t) in [(false, 0u32), (true, 60_000)] {
        gpu.set_copied(copied);
        if let Err(e) = body(gpu, &mut r, t, if copied { "copied" } else { "made" }) {
            r.check("ran", false, e);
        }
    }
    gpu.set_copied(false);
    r
}

/// What the program stores for a view starting at dword `first` of `data`.
fn want(data: &[u32], first: usize) -> Vec<u32> {
    let mut w = data[first..first + 8].to_vec();
    w.push(data[first + 9]);
    w
}

fn read(gpu: &Gpu, prog: &Program, t: u32) -> crate::gpu::R<Vec<u32>> {
    // One thread; probe() dispatches one group (of one thread, as the program declares).
    let mut got = probe(gpu, prog, t, 64)?;
    got.truncate(CONSTANT_DWORDS);
    Ok(got)
}

fn body(gpu: &Gpu, r: &mut Report, t: u32, how: &str) -> crate::gpu::R<()> {
    let raw = gpu.program(&constants(ResourceType::Srv))?;
    let cbv = gpu.program(&constants(ResourceType::Cbv))?;
    let words = 64 * 1024u32;
    let data: Vec<u32> = (0..words).map(|i| pattern(0xC0, i)).collect();

    // On a committed buffer and on a reserved one bound from a heap (the mirror's shape).
    let committed = gpu.card_buffer(u64::from(words) * 4)?;
    let heap = gpu.card_heap(4 * TILE)?;
    let reserved = gpu.reserved(1 << 30)?;
    // Bound at a high tile, as a title address would be.
    gpu.map_tiles(&reserved, &heap, &[Bind { at: 9000, heap_tile: 0, count: 4 }]);
    let base_reserved = 9000 * TILE;
    // And above 4 GiB of a 64 GiB reserved buffer (the mirror's size).
    let heap_hi = gpu.card_heap(4 * TILE)?;
    let big = gpu.reserved(64 << 30)?;
    gpu.map_tiles(&big, &heap_hi, &[Bind { at: 70_000, heap_tile: 0, count: 4 }]);
    for (name, buf, base) in [
        ("committed", &committed, 0u64),
        ("reserved", &reserved, base_reserved),
        ("reserved 64 GiB at 4.27 GiB", &big, 70_000 * TILE),
    ] {
        let name = format!("{how}: {name}");
        fill(gpu, buf, base, &data)?;
        // Raw views at 16-byte offsets (the title's constants sit on 16).
        for off in [0u64, 16, 32, 48, 272, 4096 + 16, 65536 + 16 * 7] {
            gpu.raw_srv(t, buf, base + off, 256);
            let got = read(gpu, &raw, t)?;
            let (bad, what) = compare(&got, &want(&data, (off / 4) as usize));
            r.check(&format!("{name}: raw view at +{off}, scalar loads"), bad == 0, what);
        }
        // For the record (does not decide the proof): raw view at +4.
        gpu.raw_srv(t, buf, base + 4, 256);
        let got = read(gpu, &raw, t)?;
        let (bad, what) = compare(&got, &want(&data, 1));
        r.say(format!("record: {name}: raw view at +4 (not on 16): {}", if bad == 0 { "reads right" } else { "WRONG" }));
        r.say(format!("        {what}"));

        // Constant-buffer views. +256: the control (legal); +16 and +64: for the record.
        // SAFETY: plain query.
        let va = unsafe { buf.GetGPUVirtualAddress() } + base;
        for off in [256u64, 16, 64] {
            gpu.cbv(t, va + off, 256);
            let got = read(gpu, &cbv, t)?;
            let (bad, what) = compare(&got, &want(&data, (off / 4) as usize));
            if off == 256 {
                r.check(&format!("{name}: CBV at +256 (control)"), bad == 0, what);
            } else {
                r.say(format!(
                    "record: {name}: CBV at +{off}: {}",
                    if bad == 0 { "reads right" } else { "WRONG" }
                ));
                r.say(format!("        {what}"));
            }
        }
        // A CBV whose size is not a multiple of 256 (vkd3d-proton leaves such a descriptor unwritten).
        gpu.cbv(t, va + 256, 256);
        gpu.cbv(t, va + 512, 48);
        let got = read(gpu, &cbv, t)?;
        let (bad, _) = compare(&got, &want(&data, 128));
        r.say(format!(
            "record: {name}: CBV of 48 bytes over a CBV at +256: {}",
            if bad == 0 { "the new one reads" } else { "not the new one (slot kept the old view or null)" }
        ));
    }
    Ok(())
}
