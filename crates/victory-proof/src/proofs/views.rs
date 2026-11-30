//! (c) Buffer views off their element: raw views not on 16 bytes, structured views not on a
//! multiple of their stride.
//!
//! D3D12 states a raw view's start in dwords (and asks for 16-byte starts) and a structured view's in
//! records, so a structured view whose start is not a multiple of its stride is not expressible.
//! The translator reads indexed (structured) loads as raw loads at index × stride, so a raw view at
//! the title's byte address serves both; this proof checks the stack honours raw views at any
//! 4-byte start, for dword and 16-byte loads, made in place or copied in from a CPU-only heap, in a
//! committed buffer and above 4 GiB of a reserved one. Also recorded: whether the host structured
//! view's stride matters at all, and an alias window (a second reserved buffer mapping the same heap
//! tiles shifted by whole tiles).

use windows::Win32::Graphics::Direct3D12::*;

use super::{compare, fill, pattern, probe};
use crate::Report;
use crate::gpu::{Bind, Gpu, R, TILE};
use crate::program::{Read, SUM_GROUP_BYTES, copy, copy4, copy_wide, sum, sum_dwords};
use crate::gpu::uav_barrier;

const N: u32 = 1024;

pub fn run(gpu: &Gpu, _o: &super::Options) -> Report {
    let mut r = Report::new("views");
    for (copied, t) in [(false, 0u32), (true, 60_000)] {
        gpu.set_copied(copied);
        if let Err(e) = body(gpu, &mut r, t, if copied { "copied" } else { "made" }) {
            r.check("ran", false, e);
        }
    }
    gpu.set_copied(false);
    r
}

fn body(gpu: &Gpu, r: &mut Report, t: u32, how: &str) -> R<()> {
    let raw = gpu.program(&copy(Read::Raw))?;
    let raw4 = gpu.program(&copy4())?;
    let words = 256 * 1024u32;
    let size = u64::from(words) * 4;
    let data: Vec<u32> = (0..words).map(|i| pattern(0xB1, i)).collect();
    let buf = gpu.card_buffer(size)?;
    fill(gpu, &buf, 0, &data)?;

    // Raw SRVs at byte offsets on and off 16: dword loads, then 16-byte loads.
    for off in [0u64, 4, 8, 12, 16, 20, 36, 4100] {
        gpu.raw_srv(t, &buf, off, u64::from(N) * 4);
        let got = probe(gpu, &raw, t, N)?;
        let (bad, what) = compare(&got, &data[(off / 4) as usize..][..N as usize]);
        r.check(&format!("{how}: raw SRV at byte {off}, dword loads"), bad == 0, what);
    }
    for off in [0u64, 4, 8, 12, 20] {
        gpu.raw_srv(t, &buf, off, u64::from(N) * 16);
        let got = probe4(gpu, &raw4, t, N)?;
        let (bad, what) = compare(&got, &data[(off / 4) as usize..][..(N * 4) as usize]);
        if off % 16 == 0 {
            r.check(&format!("{how}: raw SRV at byte {off}, 16-byte loads and stores"), bad == 0, what);
        } else {
            r.say(format!("record: {how}: raw SRV at byte {off} (off 16), 16-byte loads: {}; {what}", if bad == 0 { "right" } else { "WRONG" }));
            if bad > 0 {
                let rounded = &data[(off / 16 * 4) as usize..][..(N * 4) as usize];
                let (b2, _) = compare(&got, rounded);
                r.say(format!("        read from the 16-byte boundary below the view's start: {}", if b2 == 0 { "yes, exactly" } else { "no" }));
            }
        }
    }
    let raw2 = gpu.program(&copy_wide(2))?;
    for off in [0u64, 4, 8, 12] {
        gpu.raw_srv(t, &buf, off, u64::from(N) * 8);
        let bytes = u64::from(N) * 8;
        let out = gpu.card_buffer(bytes)?;
        gpu.raw_uav(t + 1, &out, 0, bytes);
        gpu.run(super::LIMIT, |l| {
            gpu.dispatch(l, &raw2, t, N.div_ceil(crate::program::GROUP));
            Ok(())
        })?;
        let got = super::copy_out(gpu, &out, 0, (N * 2) as usize)?;
        let (bad, what) = compare(&got, &data[(off / 4) as usize..][..(N * 2) as usize]);
        r.say(format!("record: {how}: raw SRV at byte {off}, 8-byte loads and stores: {}; {what}", if bad == 0 { "right" } else { "WRONG" }));
    }
    if t == 0 {
        split_cost(gpu, r)?;
    }

    // Views ending at the buffer's last byte, starting on and off 16.
    {
        let end_view = size - u64::from(N) * 4;
        for start in [end_view - 4, end_view, end_view + 4] {
            let bytes = size - start;
            gpu.raw_srv(t, &buf, start, bytes);
            let n = (bytes / 4) as u32;
            let got = probe(gpu, &raw, t, n)?;
            let (bad, what) = compare(&got, &data[(start / 4) as usize..]);
            r.check(&format!("{how}: raw SRV from byte {start} to the end ({bytes} bytes)"), bad == 0, what);
        }
    }

    // A raw UAV at byte 4: stores land at 4.., byte 0..4 untouched.
    {
        let dst = gpu.card_buffer(64 * 1024)?;
        fill(gpu, &dst, 0, &vec![0xDEAD_BEEF; 16 * 1024])?;
        gpu.raw_srv(t, &buf, 0, u64::from(N) * 4);
        let out = probe_into(gpu, &raw, t, &dst, 4, N)?;
        let mut want = vec![0xDEAD_BEEF];
        want.extend_from_slice(&data[..N as usize]);
        want.push(0xDEAD_BEEF);
        let (bad, what) = compare(&out, &want);
        r.check(&format!("{how}: raw UAV at byte 4 (stores)"), bad == 0, what);
    }

    // Structured records not on their stride, through a raw view at their byte address (what the
    // translator's index × stride reads need): stride 12 at byte 8.
    {
        let prog = gpu.program(&copy(Read::Structured(12)))?;
        gpu.raw_srv(t, &buf, 8, u64::from(N) * 12);
        let got = probe(gpu, &prog, t, N)?;
        let want: Vec<u32> = (0..N as usize).map(|i| data[2 + i * 3]).collect();
        let (bad, what) = compare(&got, &want);
        r.check(&format!("{how}: stride-12 records at byte 8, indexed loads through a raw view"), bad == 0, what);
    }
    // For the record: host structured views. Stride 12 at byte 12 (expressible), and the same byte
    // start with a wrong host stride (16): does the host stride matter to a translated shader?
    for (host_stride, first, label) in [(12u32, 1u64, "right"), (16, 3, "wrong")] {
        let prog = gpu.program(&copy(Read::Structured(12)))?;
        gpu.structured_srv(t, &buf, first, u64::from(N), host_stride);
        let got = probe(gpu, &prog, t, N)?;
        let base = (first * u64::from(host_stride) / 4) as usize;
        let want: Vec<u32> = (0..N as usize).map(|i| data[base + i * 3]).collect();
        let (bad, what) = compare(&got, &want);
        r.say(format!(
            "record: {how}: structured host view, {label} stride {host_stride}, records at byte {}: {}; {what}",
            first * u64::from(host_stride),
            if bad == 0 { "reads as raw at index × 12" } else { "differs" }
        ));
    }

    // Above 4 GiB of a large reserved buffer (the mirror's place for title memory).
    {
        let heap = gpu.card_heap(4 * TILE)?;
        let big = gpu.reserved(64 << 30)?;
        let at = 70_000u32; // 4.27 GiB
        gpu.map_tiles(&big, &heap, &[Bind { at, heap_tile: 0, count: 4 }]);
        let base = u64::from(at) * TILE;
        fill(gpu, &big, base, &data[..(4 * TILE / 4) as usize])?;
        for off in [4u64, 8, 16] {
            gpu.raw_srv(t, &big, base + off, u64::from(N) * 16);
            let got = probe(gpu, &raw, t, N)?;
            let (bad, what) = compare(&got, &data[(off / 4) as usize..][..N as usize]);
            r.check(&format!("{how}: reserved 64 GiB, raw SRV at 4.27 GiB + {off}, dword loads"), bad == 0, what);
            let got = probe4(gpu, &raw4, t, N)?;
            let (bad, what) = compare(&got, &data[(off / 4) as usize..][..(N * 4) as usize]);
            if off % 16 == 0 {
                r.check(&format!("{how}: reserved 64 GiB, raw SRV at 4.27 GiB + {off}, 16-byte loads"), bad == 0, what);
            } else {
                r.say(format!("record: {how}: reserved 64 GiB at 4.27 GiB + {off}, 16-byte loads: {}", if bad == 0 { "right" } else { "WRONG" }));
            }
        }
    }

    // For the record: alias windows (same reads as the raw way; only the view's start differs).
    let heap = gpu.card_heap(4 * TILE)?;
    let home = gpu.reserved(4 * TILE)?;
    gpu.map_tiles(&home, &heap, &[Bind { at: 0, heap_tile: 0, count: 4 }]);
    fill(gpu, &home, 0, &data[..(4 * TILE / 4) as usize])?;
    for (stride, at) in [(12u64, 8u64), (20, 8), (32, 16)] {
        let Some(j) = (0..stride).find(|j| (j * TILE + at).is_multiple_of(stride)) else {
            r.say(format!("record: alias window: stride {stride} at byte {at}: no tile shift works"));
            continue;
        };
        let window = gpu.reserved((j + 4) * TILE)?;
        gpu.map_tiles(&window, &heap, &[Bind { at: j as u32, heap_tile: 0, count: 4 }]);
        let prog = gpu.program(&copy(Read::Structured(stride as u32)))?;
        let first = (j * TILE + at) / stride;
        gpu.structured_srv(t, &window, first, u64::from(N), stride as u32);
        let got = probe(gpu, &prog, t, N)?;
        let s = (stride / 4) as usize;
        let want: Vec<u32> = (0..N as usize).map(|i| data[(at / 4) as usize + i * s]).collect();
        let (bad, what) = compare(&got, &want);
        r.say(format!("record: {how}: alias window stride {stride} at byte {at} (shift {j}): {what}"));
        let _ = bad;
    }
    Ok(())
}

/// What splitting 16-byte loads into dword loads costs: `sum` against `sum_dwords` over 128 MiB.
fn split_cost(gpu: &Gpu, r: &mut Report) -> R<()> {
    let bytes = 128u64 << 20;
    let groups = (bytes / SUM_GROUP_BYTES) as u32;
    let src = gpu.card_buffer(bytes)?;
    let out = gpu.card_buffer(u64::from(groups) * 64 * 4)?;
    gpu.raw_srv(300, &src, 0, bytes);
    gpu.raw_uav(301, &out, 0, u64::from(groups) * 64 * 4);
    let mut res = Vec::new();
    for (name, prog) in [("16-byte loads", gpu.program(&sum())?), ("dword loads", gpu.program(&sum_dwords())?)] {
        let rb = gpu.readback(30 * 8)?;
        gpu.run(super::LIMIT, |l| {
            gpu.timestamp(l, 0);
            for k in 0..23 {
                gpu.dispatch(l, &prog, 300, groups);
                // SAFETY: live resource.
                unsafe { l.ResourceBarrier(&[uav_barrier(&out)]) };
                gpu.timestamp(l, k + 1);
            }
            gpu.resolve_timestamps(l, 24, &rb);
            Ok(())
        })?;
        let ts = gpu.read(&rb, 0, 48)?;
        let ts: Vec<u64> = ts.chunks(2).map(|c| u64::from(c[0]) | u64::from(c[1]) << 32).collect();
        let mut ms: Vec<f64> = (3..23).map(|k| gpu.ms(ts[k + 1] - ts[k])).collect();
        let med = super::median(&mut ms);
        r.say(format!("record: split cost: {name}: median {med:.3} ms over 128 MiB"));
        res.push(med);
    }
    r.say(format!("record: split cost: dword/16-byte {:.3}", res[1] / res[0]));
    Ok(())
}

/// As [`probe`] for [`copy4`]: `n` threads, `4n` dwords back.
fn probe4(gpu: &Gpu, prog: &crate::gpu::Program, t: u32, n: u32) -> R<Vec<u32>> {
    // probe() runs n threads and returns n dwords; ask for 4n dwords of UAV with n threads.
    let bytes = u64::from(n) * 16;
    let out = gpu.card_buffer(bytes)?;
    gpu.raw_uav(t + 1, &out, 0, bytes);
    gpu.run(super::LIMIT, |l| {
        gpu.dispatch(l, prog, t, n.div_ceil(crate::program::GROUP));
        Ok(())
    })?;
    super::copy_out(gpu, &out, 0, (n * 4) as usize)
}

/// As [`probe`], with the UAV a raw view at byte `offset` of `dst`; returns `n + 2` dwords of `dst`
/// from byte `offset - 4`.
fn probe_into(
    gpu: &Gpu,
    prog: &crate::gpu::Program,
    t: u32,
    dst: &ID3D12Resource,
    offset: u64,
    n: u32,
) -> R<Vec<u32>> {
    gpu.raw_uav(t + 1, dst, offset, u64::from(n) * 4);
    gpu.run(super::LIMIT, |l| {
        gpu.dispatch(l, prog, t, n.div_ceil(crate::program::GROUP));
        Ok(())
    })?;
    super::copy_out(gpu, dst, offset - 4, n as usize + 2)
}
