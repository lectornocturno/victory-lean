//! The card's largest shader-visible view heap (session D2, before the heap fold): a binary search
//! on heap creation between the portable 1,000,000 and 2^21, with the test bed's own 65,536-slot
//! heap alive beside it (as the core's are), then a read through the top slots of a heap of the
//! largest size found (a raw view at the next-to-last slot copied by a translated shader into a raw
//! view at the last), so "created" is checked to mean "usable to its end". No title data.

use windows::Win32::Graphics::Direct3D12::*;

use super::{LIMIT, compare, fill, pattern};
use crate::Report;
use crate::gpu::{Gpu, R, transition};
use crate::program::{GROUP, Read, copy};

const LOW: u32 = 1_000_000;
const HIGH: u32 = 1 << 21;
const N: u32 = 1024;

pub fn run(gpu: &Gpu, _o: &super::Options) -> Report {
    let mut r = Report::new("heaplimit");
    if let Err(e) = body(gpu, &mut r) {
        r.check("ran", false, e);
    }
    r
}

fn fits(gpu: &Gpu, count: u32) -> Option<ID3D12DescriptorHeap> {
    // SAFETY: plain heap creation.
    unsafe {
        gpu.dev
            .CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: count,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .ok()
    }
}

fn body(gpu: &Gpu, r: &mut Report) -> R<()> {
    r.check("1,000,000 views fit", fits(gpu, LOW).is_some(), LOW);
    r.say(format!("2^21 views fit: {}", fits(gpu, HIGH).is_some()));
    // Largest count that is created: lo fits, hi does not.
    let (mut lo, mut hi) = (LOW, HIGH);
    if fits(gpu, HIGH).is_some() {
        lo = HIGH;
    } else {
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if fits(gpu, mid).is_some() { lo = mid } else { hi = mid }
        }
    }
    r.say(format!("largest shader-visible view heap created: {lo} views ({} bytes at 32 a view)", u64::from(lo) * 32));
    // Twice more at that size and once just above (repeatable, not a passing state of the allocator).
    let again = (0..2).all(|_| fits(gpu, lo).is_some());
    r.check("the largest size is created again", again, lo);
    if lo < HIGH {
        r.check("one more is refused again", fits(gpu, lo + 1).is_none(), lo + 1);
    }
    // Two heaps of the largest size at once (the core has a view heap and the key cache's CPU heap,
    // but only one shader-visible view heap): recorded, not checked.
    let a = fits(gpu, lo);
    r.say(format!("a second heap of {lo} beside a first: {}", a.is_some() && fits(gpu, lo).is_some()));
    drop(a);

    // Usable to its end: a raw SRV at slot lo-2 read by a translated copy into a raw UAV at lo-1.
    let heap = fits(gpu, lo).ok_or("the largest heap not created for the read")?;
    let prog = gpu.program(&copy(Read::Raw))?;
    let data: Vec<u32> = (0..N).map(|i| pattern(0x5A, i)).collect();
    let src = gpu.card_buffer(u64::from(N) * 4)?;
    fill(gpu, &src, 0, &data)?;
    let out = gpu.card_buffer(u64::from(N) * 4)?;
    let rb = gpu.readback(u64::from(N) * 4)?;
    let table = lo - 2;
    // SAFETY: live heap and resources; both slots inside the heap.
    unsafe {
        let step = gpu.dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let cpu = heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu + i as usize * step };
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: N, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW },
            },
        };
        gpu.dev.CreateShaderResourceView(&src, Some(&srv), at(table));
        let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: N, Flags: D3D12_BUFFER_UAV_FLAG_RAW, ..Default::default() },
            },
        };
        gpu.dev.CreateUnorderedAccessView(&out, None, Some(&uav), at(table + 1));
    }
    gpu.run(LIMIT, |l| {
        let mut ud = vec![0u32; prog.shader.user_data_dwords().max(1) as usize];
        for u in &prog.shader.user_data {
            ud[u.index as usize] = table * 32;
        }
        // SAFETY: live objects.
        unsafe {
            l.SetDescriptorHeaps(&[Some(heap.clone())]);
            l.SetComputeRootSignature(&prog.root);
            l.SetPipelineState(&prog.pso);
            l.SetComputeRoot32BitConstants(0, ud.len() as u32, ud.as_ptr().cast(), 0);
            l.Dispatch(N.div_ceil(GROUP), 1, 1);
            l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            l.CopyBufferRegion(&rb, 0, &out, 0, u64::from(N) * 4);
        }
        Ok(())
    })?;
    let got = gpu.read(&rb, 0, N as usize)?;
    let (bad, what) = compare(&got, &data);
    r.check(&format!("a shader reads slot {} and writes slot {} of a {lo}-view heap", table, table + 1), bad == 0, what);
    // For the fold: the host title slots (less the null slot, and less M3's 257 by-address views when
    // they are in) against the 1,245,184-slot title heap and the census's holes (210,944 slots).
    for (what, reserved) in [("main", 1u32), ("with M3's 257 views", 258)] {
        let host = lo - reserved;
        // (The identity piece ends on a 2,048-slot chunk, so no table crosses it.)
        let identity = host / 2048 * 2048;
        let past = 1_245_184u32.saturating_sub(identity);
        r.say(format!(
            "fold ({what}): host title slots {host}, identity to {identity} (chunk), past it {past}, holes 210944, spare {}",
            210_944i64 - i64::from(past)
        ));
    }
    Ok(())
}
