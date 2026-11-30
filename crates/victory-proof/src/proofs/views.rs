//! (c) Buffer views off their element: raw views not on 16 bytes, structured views not on a
//! multiple of their stride.
//!
//! D3D12 states a raw view's start in dwords and a structured view's in records, so a raw view at
//! byte 4 is expressible (whether the stack honours it is the question) and a structured view whose
//! start is not a multiple of its stride from the buffer's start is not expressible at all. For the
//! latter two ways out are tried: reading the records through a raw view (what a translator change
//! would do: index × stride), and an alias window, a second reserved buffer whose tiles map the same
//! heap tiles shifted by whole tiles, so that the start becomes a multiple of the stride in it.

use windows::Win32::Graphics::Direct3D12::*;

use super::{compare, fill, pattern, probe};
use crate::Report;
use crate::gpu::{Bind, Gpu, TILE};
use crate::program::{Read, copy};

const N: u32 = 1024;

pub fn run(gpu: &Gpu, _o: &super::Options) -> Report {
    let mut r = Report::new("views");
    if let Err(e) = body(gpu, &mut r) {
        r.check("ran", false, e);
    }
    r
}

fn body(gpu: &Gpu, r: &mut Report) -> crate::gpu::R<()> {
    let raw = gpu.program(&copy(Read::Raw))?;
    let words = 256 * 1024u32;
    let data: Vec<u32> = (0..words).map(|i| pattern(0xB1, i)).collect();
    let buf = gpu.card_buffer(u64::from(words) * 4)?;
    fill(gpu, &buf, 0, &data)?;

    // Raw SRVs at byte offsets on and off 16.
    for off in [0u64, 4, 8, 12, 16, 20, 36, 4100] {
        gpu.raw_srv(0, &buf, off, u64::from(N) * 4);
        let got = probe(gpu, &raw, 0, N)?;
        let want = &data[(off / 4) as usize..][..N as usize];
        let (bad, what) = compare(&got, want);
        r.check(&format!("raw SRV at byte {off}"), bad == 0, what);
    }

    // A raw UAV at byte 4: stores land at 4.., byte 0..4 untouched.
    {
        let dst = gpu.card_buffer(64 * 1024)?;
        fill(gpu, &dst, 0, &vec![0xDEAD_BEEF; 16 * 1024])?;
        gpu.raw_srv(0, &buf, 0, u64::from(N) * 4);
        // probe() makes its own UAV at slot 1; make one at byte 4 of `dst` instead.
        let out = probe_into(gpu, &raw, &dst, 4, N)?;
        let mut want = vec![0xDEAD_BEEF];
        want.extend_from_slice(&data[..N as usize]);
        want.push(0xDEAD_BEEF);
        let (bad, what) = compare(&out, &want);
        r.check("raw UAV at byte 4 (stores)", bad == 0, what);
    }

    // Structured, stride 12: at byte 12 (a stride multiple, not on 16), expressible.
    for (stride, first) in [(12u32, 1u64), (12, 3), (20, 1), (24, 2)] {
        let prog = gpu.program(&copy(Read::Structured(stride)))?;
        gpu.structured_srv(0, &buf, first, u64::from(N), stride);
        let got = probe(gpu, &prog, 0, N)?;
        let s = (stride / 4) as usize;
        let base = first as usize * s;
        let want: Vec<u32> = (0..N as usize).map(|i| data[base + i * s]).collect();
        let (bad, what) = compare(&got, &want);
        r.check(
            &format!("structured stride {stride} at byte {} (record {first})", first * u64::from(stride)),
            bad == 0,
            what,
        );
    }

    // Structured, not on its stride: records start at byte 8 of the buffer. Way 1: raw view at 8,
    // records read at index × stride (the copy program reads dword i at 4i, so read stride-4 records,
    // i.e. check the raw view reaches every record's first dword).
    {
        let stride = 12usize;
        gpu.raw_srv(0, &buf, 8, (N as u64) * stride as u64);
        let got = probe(gpu, &raw, 0, N * 3)?;
        let want: Vec<u32> = (0..N as usize).map(|i| data[2 + i * 3]).collect();
        let got: Vec<u32> = (0..N as usize).map(|i| got[i * 3]).collect();
        let (bad, what) = compare(&got, &want);
        r.check("stride 12 at byte 8 through a raw view at 8 (index × stride)", bad == 0, what);
    }

    // Way 2: alias windows. The data sits in heap tile 0 at byte `at`; a reserved window maps heap
    // tile 0 at its tile `j`, so the records start at window byte j·64K + at.
    let heap = gpu.card_heap(4 * TILE)?;
    let home = gpu.reserved(4 * TILE)?;
    gpu.map_tiles(&home, &heap, &[Bind { at: 0, heap_tile: 0, count: 4 }]);
    fill(gpu, &home, 0, &data[..(4 * TILE / 4) as usize])?;
    for (stride, at) in [(12u64, 8u64), (20, 8), (24, 8), (12, 4), (32, 16)] {
        let Some(j) = (0..stride).find(|j| (j * TILE + at).is_multiple_of(stride)) else {
            r.say(format!("alias window: stride {stride} at byte {at}: no tile shift works (gcd of 64K and the stride)"));
            continue;
        };
        let window = gpu.reserved((j + 4) * TILE)?;
        gpu.map_tiles(&window, &heap, &[Bind { at: j as u32, heap_tile: 0, count: 4 }]);
        let prog = gpu.program(&copy(Read::Structured(stride as u32)))?;
        let first = (j * TILE + at) / stride;
        gpu.structured_srv(0, &window, first, u64::from(N), stride as u32);
        let got = probe(gpu, &prog, 0, N)?;
        let s = (stride / 4) as usize;
        let want: Vec<u32> = (0..N as usize).map(|i| data[(at / 4) as usize + i * s]).collect();
        let (bad, what) = compare(&got, &want);
        r.check(
            &format!("alias window: stride {stride} at byte {at} (shift {j} tiles, record {first})"),
            bad == 0,
            what,
        );
    }
    Ok(())
}

/// As [`probe`], with the UAV a raw view at byte `offset` of `dst`; returns `n + 2` dwords of `dst`
/// from byte `offset - 4`.
fn probe_into(
    gpu: &Gpu,
    prog: &crate::gpu::Program,
    dst: &ID3D12Resource,
    offset: u64,
    n: u32,
) -> crate::gpu::R<Vec<u32>> {
    gpu.raw_uav(1, dst, offset, u64::from(n) * 4);
    gpu.run(super::LIMIT, |l| {
        gpu.dispatch(l, prog, 0, n.div_ceil(crate::program::GROUP));
        Ok(())
    })?;
    super::copy_out(gpu, dst, offset - 4, n as usize + 2)
}
