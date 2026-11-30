//! (d) Card-side buffer copies recorded at list position, in order with the dispatches that read
//! them: the new core runs title buffer copies mirror to mirror, inside one mirror buffer.
//!
//! Per iteration `it` of a list, on one mirror buffer M (regions A, B, C, D) and an output buffer:
//!  1. copy upload[it] → M.A          (the sync list's upload)
//!  2. copy M.A → M.B                 (a title copy, same buffer)
//!  3. dispatch: read M.B → out1[it]
//!  4. dispatch: read out1[it] → M.C  (a card write into the mirror, UAV)
//!  5. copy M.C → M.D                 (a title copy of card-written data)
//!  6. dispatch: read M.D → out2[it]
//!
//! Each iteration's data differs, so a step that ran early or late shows another iteration's data.
//!
//! Variants: enhanced barriers (buffer barriers, the design's way), legacy transitions (cannot
//! legally express a same-buffer copy: for the record), and a negative control without the
//! copy→read barriers (shows whether the test can see a missing barrier at all).

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::{LIMIT, compare, pattern};
use crate::Report;
use crate::gpu::{Bind, Gpu, Program, R, TILE, transition};
use crate::program::{GROUP, Read, copy};

const LISTS: u32 = 4;
/// (region bytes, iterations per list): small regions many times, and large ones (a longer copy,
/// a wider window for a missing barrier to show).
const SIZES: [(u64, u32); 2] = [(1 << 20, 16), (8 << 20, 4)]; // (8 MiB: 32768 groups, under the 65535 limit)

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Way {
    Enhanced,
    Legacy,
    NoCopyBarriers,
    /// No barrier inside the iterations at all.
    NoBarriers,
    /// Step 3 recorded before step 2 (with barriers): out1 must hold the previous iteration's data,
    /// out2 the right data. Shows the check tells list positions apart.
    Swapped,
}

pub fn run(gpu: &Gpu, _o: &super::Options) -> Report {
    let mut r = Report::new("copies");
    if let Err(e) = body(gpu, &mut r) {
        r.check("ran", false, e);
    }
    r
}

fn body(gpu: &Gpu, r: &mut Report) -> R<()> {
    let mut o12 = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
    // SAFETY: plain query.
    let _ = unsafe {
        gpu.dev.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12, (&raw mut o12).cast(), size_of_val(&o12) as u32)
    };
    let enhanced = o12.EnhancedBarriersSupported.as_bool();
    r.check("enhanced barriers supported", enhanced, enhanced);
    let prog = gpu.program(&copy(Read::Raw))?;
    let most = SIZES.iter().map(|s| s.0).max().unwrap_or(0);
    let committed = gpu.card_buffer(8 * most)?;
    let heap = gpu.card_heap(8 * most)?;
    let reserved = gpu.reserved(1 << 32)?;
    let at = 20_000u32; // a high tile
    gpu.map_tiles(&reserved, &heap, &[Bind { at, heap_tile: 0, count: (8 * most / TILE) as u32 }]);
    raw_control(gpu, &prog, r)?;
    for (name, m, base) in [("committed", &committed, 0u64), ("reserved", &reserved, u64::from(at) * TILE)] {
        for (region, iterations) in SIZES {
        for way in [Way::Enhanced, Way::Legacy, Way::NoCopyBarriers, Way::NoBarriers, Way::Swapped] {
            if way != Way::Legacy && !enhanced {
                continue;
            }
            let (bad, total, what) = variant(gpu, &prog, m, base, way, region, iterations)?;
            let label = format!("{name}, {way:?}: {} MiB regions, {LISTS} lists × {iterations} iterations", region >> 20);
            match way {
                Way::Enhanced => r.check(&label, bad == 0, &what),
                // Every out1 (and out2, copied from it) holds the previous iteration's data.
                Way::Swapped => r.check(&format!("{label} (control: reads recorded before the copy see the previous data)"), bad == 0, &what),
                _ => r.say(format!("record: {label}: {bad} of {total} reads wrong; {what}")),
            }
        }
        }
    }
    Ok(())
}

/// Copy → read in one direction only: a 64 MiB upload copy into a buffer, then a dispatch that reads
/// the copy's last 1 MiB, with and without a barrier between them. Without one the read should
/// sometimes see the old data (the control); with one, never.
fn raw_control(gpu: &Gpu, prog: &Program, r: &mut Report) -> R<()> {
    let big = 64u64 << 20;
    let tail = 1u64 << 20;
    let words = (tail / 4) as u32;
    let m = gpu.card_buffer(big)?;
    let out = gpu.card_buffer(tail)?;
    for barrier in [false, true] {
        let mut stale = 0;
        let lists = 12u32;
        for k in 0..lists {
            let data: Vec<u32> = (0..(big / 4) as u32).map(|i| pattern(0x40 + k, i)).collect();
            let up = gpu.upload(&data)?;
            gpu.raw_srv(500, &m, big - tail, tail);
            gpu.raw_uav(501, &out, 0, tail);
            gpu.run(LIMIT, |l| {
                // SAFETY: in range.
                unsafe { l.CopyBufferRegion(&m, 0, &up, 0, big) };
                if barrier {
                    eb(l, &m, (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_COMPUTE_SHADING), (D3D12_BARRIER_ACCESS_COPY_DEST, D3D12_BARRIER_ACCESS_SHADER_RESOURCE))?;
                }
                gpu.dispatch(l, prog, 500, words / GROUP);
                Ok(())
            })?;
            let got = super::copy_out(gpu, &out, 0, words as usize)?;
            let (n, _) = compare(&got, &data[((big - tail) / 4) as usize..]);
            if n > 0 {
                stale += 1;
            }
        }
        let label = format!("copy → read, 64 MiB copy then a read of its last 1 MiB, {}", if barrier { "with a barrier" } else { "no barrier (control)" });
        if barrier {
            r.check(&label, stale == 0, format!("{stale} of {lists} lists read old data"));
        } else {
            r.say(format!("record: {label}: {stale} of {lists} lists read old data"));
        }
    }
    Ok(())
}

fn eb(
    l: &ID3D12GraphicsCommandList,
    res: &ID3D12Resource,
    sync: (D3D12_BARRIER_SYNC, D3D12_BARRIER_SYNC),
    access: (D3D12_BARRIER_ACCESS, D3D12_BARRIER_ACCESS),
) -> R<()> {
    let l7: ID3D12GraphicsCommandList7 = l.cast().map_err(crate::gpu::err)?;
    let b = D3D12_BUFFER_BARRIER {
        SyncBefore: sync.0,
        SyncAfter: sync.1,
        AccessBefore: access.0,
        AccessAfter: access.1,
        pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
        Offset: 0,
        Size: u64::MAX,
    };
    let g = D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_BUFFER,
        NumBarriers: 1,
        Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: &b },
    };
    // SAFETY: the barrier lives through the call.
    unsafe { l7.Barrier(&[g]) };
    drop(std::mem::ManuallyDrop::into_inner(b.pResource));
    Ok(())
}

/// One variant; returns (wrong reads, reads, first mismatch).
#[allow(clippy::too_many_arguments, non_snake_case)]
fn variant(
    gpu: &Gpu,
    prog: &Program,
    m: &ID3D12Resource,
    base: u64,
    way: Way,
    REGION: u64,
    ITERATIONS: u32,
) -> R<(usize, usize, String)> {
    let DWORDS = (REGION / 4) as u32;
    let [a, b, c, d] = [0, 2, 4, 6].map(|k| base + k * REGION);
    let out = gpu.card_buffer(2 * u64::from(ITERATIONS) * REGION)?;
    let rb = gpu.readback(2 * u64::from(ITERATIONS) * REGION)?;
    let (mut bad, mut total, mut first) = (0, 0, String::new());
    for list in 0..LISTS {
        let tag = |it: u32| 0x10 + list * ITERATIONS + it;
        let data: Vec<u32> =
            (0..ITERATIONS).flat_map(|it| (0..DWORDS).map(move |i| pattern(tag(it), i))).collect();
        let up = gpu.upload(&data)?;
        let out1 = |it: u32| u64::from(it) * REGION;
        let out2 = |it: u32| u64::from(ITERATIONS + it) * REGION;
        // Views: per iteration three tables of two slots.
        for it in 0..ITERATIONS {
            let s = it * 8;
            gpu.raw_srv(s, m, b, REGION);
            gpu.raw_uav(s + 1, &out, out1(it), REGION);
            gpu.raw_srv(s + 2, &out, out1(it), REGION);
            gpu.raw_uav(s + 3, m, c, REGION);
            gpu.raw_srv(s + 4, m, d, REGION);
            gpu.raw_uav(s + 5, &out, out2(it), REGION);
        }
        let groups = DWORDS / GROUP;
        use D3D12_BARRIER_ACCESS_COPY_DEST as CD;
        use D3D12_BARRIER_ACCESS_COPY_SOURCE as CS;
        use D3D12_BARRIER_ACCESS_SHADER_RESOURCE as SR;
        use D3D12_BARRIER_ACCESS_UNORDERED_ACCESS as UA;
        use D3D12_BARRIER_SYNC_COMPUTE_SHADING as COMPUTE;
        use D3D12_BARRIER_SYNC_COPY as COPY;
        use D3D12_RESOURCE_STATE_COPY_DEST as SCD;
        use D3D12_RESOURCE_STATE_COPY_SOURCE as SCS;
        use D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE as SSR;
        use D3D12_RESOURCE_STATE_UNORDERED_ACCESS as SUA;
        let both = |x: D3D12_BARRIER_SYNC, y: D3D12_BARRIER_SYNC| D3D12_BARRIER_SYNC(x.0 | y.0);
        let either = |x: D3D12_BARRIER_ACCESS, y: D3D12_BARRIER_ACCESS| D3D12_BARRIER_ACCESS(x.0 | y.0);
        gpu.run(LIMIT, |l| {
            // SAFETY: live resources; ranges inside them.
            unsafe {
                if way == Way::Legacy {
                    // M is promoted to COPY_DEST by the first copy; `out` starts as UAV.
                    l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_COMMON, SUA)]);
                }
                for it in 0..ITERATIONS {
                    let s = it * 8;
                    let copy_barriers = !matches!(way, Way::NoCopyBarriers | Way::NoBarriers);
                    let all_barriers = way != Way::NoBarriers;
                    // 1. upload → A
                    l.CopyBufferRegion(m, a, &up, u64::from(it) * REGION, REGION);
                    match way {
                        Way::Legacy => l.ResourceBarrier(&[transition(m, SCD, SCS)]),
                        _ if copy_barriers => eb(l, m, (COPY, COPY), (CD, CS))?,
                        _ => {}
                    }
                    if way == Way::Swapped {
                        // 3 before 2.
                        gpu.dispatch(l, prog, s, groups);
                        eb(l, m, (both(COMPUTE, COPY), COPY), (either(SR, CS), CD))?;
                    }
                    // 2. A → B, same buffer
                    l.CopyBufferRegion(m, b, m, a, REGION);
                    match way {
                        Way::Legacy => l.ResourceBarrier(&[transition(m, SCS, SSR)]),
                        _ if copy_barriers => eb(l, m, (COPY, COMPUTE), (CD, SR))?,
                        _ => {}
                    }
                    // 3. B → out1
                    if way != Way::Swapped {
                        gpu.dispatch(l, prog, s, groups);
                    }
                    match way {
                        Way::Legacy => l.ResourceBarrier(&[transition(&out, SUA, SSR), transition(m, SSR, SUA)]),
                        Way::NoBarriers => {}
                        _ => {
                            eb(l, &out, (COMPUTE, COMPUTE), (UA, SR))?;
                            eb(l, m, (COMPUTE, COMPUTE), (SR, UA))?;
                        }
                    }
                    // 4. out1 → C (card write into the mirror)
                    gpu.dispatch(l, prog, s + 2, groups);
                    match way {
                        Way::Legacy => l.ResourceBarrier(&[transition(m, SUA, SCS), transition(&out, SSR, SUA)]),
                        Way::NoBarriers => {}
                        _ => {
                            eb(l, m, (COMPUTE, COPY), (UA, CS))?;
                            eb(l, &out, (COMPUTE, COMPUTE), (SR, UA))?;
                        }
                    }
                    // 5. C → D, same buffer
                    l.CopyBufferRegion(m, d, m, c, REGION);
                    match way {
                        Way::Legacy => l.ResourceBarrier(&[transition(m, SCS, SSR)]),
                        _ if copy_barriers => eb(l, m, (COPY, COMPUTE), (CD, SR))?,
                        _ => {}
                    }
                    // 6. D → out2
                    gpu.dispatch(l, prog, s + 4, groups);
                    // Before the next iteration writes A again.
                    match way {
                        Way::Legacy => l.ResourceBarrier(&[transition(m, SSR, SCD)]),
                        _ if all_barriers => eb(l, m, (both(COMPUTE, COPY), COPY), (either(SR, CS), CD))?,
                        _ => {}
                    }
                }
                match way {
                    Way::Legacy => l.ResourceBarrier(&[transition(&out, SUA, SCS)]),
                    _ => eb(l, &out, (COMPUTE, COPY), (UA, CS))?,
                }
                l.CopyBufferRegion(&rb, 0, &out, 0, 2 * u64::from(ITERATIONS) * REGION);
            }
            Ok(())
        })?;
        let got = gpu.read(&rb, 0, (2 * ITERATIONS * DWORDS) as usize)?;
        if way == Way::Swapped {
            // Iteration it ≥ 1: both outputs must equal iteration it-1's data exactly.
            for it in 1..ITERATIONS {
                let want = &data[((it - 1) * DWORDS) as usize..][..DWORDS as usize];
                for half in [it, ITERATIONS + it] {
                    let (n, what) = compare(&got[(half * DWORDS) as usize..][..DWORDS as usize], want);
                    total += 1;
                    if n > 0 {
                        bad += 1;
                        if first.is_empty() {
                            first = format!("list {list} iteration {it}: not the previous data: {what}");
                        }
                    }
                }
            }
            continue;
        }
        for it in 0..ITERATIONS {
            let want = &data[(it * DWORDS) as usize..][..DWORDS as usize];
            for (k, half) in [it, ITERATIONS + it].into_iter().enumerate() {
                let (n, what) = compare(&got[(half * DWORDS) as usize..][..DWORDS as usize], want);
                total += 1;
                if n > 0 {
                    bad += 1;
                    if first.is_empty() {
                        first = format!("list {list} iteration {it} out{}: {what}", k + 1);
                    }
                }
            }
        }
    }
    if first.is_empty() {
        first = format!("all {total} reads right");
    }
    Ok((bad, total, first))
}
